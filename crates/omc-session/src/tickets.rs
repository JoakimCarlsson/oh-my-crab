//! Questions put to the client under a ticket, and the answers that come back for them.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::oneshot;

/// The questions of one family still waiting for an answer, by ticket, and the ticket the next one is put under.
#[derive(Debug)]
pub(crate) struct Tickets<A> {
    /// The questions waiting, by ticket.
    pending: Mutex<HashMap<u64, oneshot::Sender<A>>>,
    /// The ticket the next question is put under.
    next: AtomicU64,
}

/// Forgets a question when dropped, so that one whose asker was dropped or gave up does not stay in the table.
struct Forget<'a, A> {
    /// The table the question is in.
    tickets: &'a Tickets<A>,
    /// The question's ticket.
    ticket: u64,
}

impl<A> Drop for Forget<'_, A> {
    /// Takes the question out of the table.
    fn drop(&mut self) {
        self.tickets.take(self.ticket);
    }
}

impl<A> Tickets<A> {
    /// An empty table whose first ticket is 1.
    pub(crate) fn new() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
        }
    }

    /// Takes the question under `ticket` out of the table, when it is still there.
    fn take(&self, ticket: u64) -> Option<oneshot::Sender<A>> {
        self.pending
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .remove(&ticket)
    }

    /// Gives `answer` to whoever waits for the question under `ticket`; an answer nobody waits for any more is dropped.
    pub(crate) fn answer(&self, ticket: u64, answer: A) {
        if let Some(waiting) = self.take(ticket) {
            let _ = waiting.send(answer);
        }
    }

    /// Puts a question under a new ticket, has `send` put it to the client, and waits up to `patience` for the answer; nothing when `send` says the client is gone, or it does not answer in time.
    ///
    /// The question is forgotten however the wait ends, including by the returned future being dropped.
    pub(crate) async fn ask(
        &self,
        send: impl FnOnce(u64) -> bool,
        patience: Duration,
    ) -> Option<A> {
        let ticket = self.next.fetch_add(1, Ordering::Relaxed);
        let (answer, answered) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .insert(ticket, answer);
        let _forget = Forget {
            tickets: self,
            ticket,
        };
        if !send(ticket) {
            return None;
        }
        tokio::time::timeout(patience, answered)
            .await
            .ok()
            .and_then(Result::ok)
    }

    /// Whether no question waits for an answer.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An answer under the ticket a question was put under reaches the asker, and the table is empty after.
    #[tokio::test]
    async fn an_answer_reaches_the_asker() {
        let tickets: Tickets<u32> = Tickets::new();
        let answer = tickets
            .ask(
                |ticket| {
                    tickets.answer(ticket, 7);
                    true
                },
                Duration::from_secs(1),
            )
            .await;
        assert_eq!(answer, Some(7));
        assert!(tickets.is_empty());
    }

    /// A question the client never answers gives up after its patience, and one whose asker is dropped is forgotten.
    #[tokio::test(start_paused = true)]
    async fn unanswered_questions_are_forgotten() {
        let tickets: Tickets<u32> = Tickets::new();
        assert_eq!(tickets.ask(|_| true, Duration::from_secs(5)).await, None);
        assert!(tickets.is_empty());
        let dropped = tokio::time::timeout(
            Duration::from_secs(1),
            tickets.ask(|_| true, Duration::from_secs(60)),
        )
        .await;
        assert!(dropped.is_err());
        assert!(tickets.is_empty());
    }
}
