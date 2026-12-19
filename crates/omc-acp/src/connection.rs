//! The client's end of the conversation: messages written to standard output, and the answers to the requests crab sent waiting for their turn.

use std::collections::HashMap;
use std::io::Write;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;
use tokio::sync::oneshot;

use super::client::Capabilities;
use super::rpc::{self, RpcError};

/// What a request crab sent is answered with.
pub(super) type Answer = Result<Value, RpcError>;

/// Writes messages to the client and matches the client's answers to the requests that await them.
#[derive(Debug, Default)]
pub(super) struct Connection {
    /// The requests sent and not yet answered, by id, each with where its answer goes.
    pending: Mutex<HashMap<u64, oneshot::Sender<Answer>>>,
    /// The id the next request is sent under.
    next: AtomicU64,
    /// What the client said it can do when it initialized the connection.
    client: Mutex<Capabilities>,
}

/// Somebody crab sends requests to and waits for the answers of.
pub(super) trait Peer: Send + Sync + 'static {
    /// Sends the request `method` with `params` and waits for its answer: the result, or the error the peer answered with.
    ///
    /// # Errors
    ///
    /// Fails with the peer's own error, or when the peer is gone before it answers.
    fn ask(&self, method: &str, params: Value) -> impl Future<Output = Answer> + Send;
}

impl Peer for Connection {
    /// Sends the client the request `method` with `params` and waits for its answer.
    fn ask(&self, method: &str, params: Value) -> impl Future<Output = Answer> + Send {
        Connection::ask(self, method, params)
    }
}

impl Connection {
    /// What the client said it can do: nothing it did not say.
    pub(super) fn client(&self) -> Capabilities {
        *self.client.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps what the client said it can do.
    pub(super) fn set_client(&self, capabilities: Capabilities) {
        *self.client.lock().unwrap_or_else(PoisonError::into_inner) = capabilities;
    }

    /// Writes `message` to standard output as one line, which nothing else ever writes to; a write that fails is reported on standard error, since a client that cannot be written to cannot be told about it.
    pub(super) fn send(&self, message: &Value) {
        let mut line = message.to_string();
        line.push('\n');
        let mut out = std::io::stdout().lock();
        if let Err(error) = out.write_all(line.as_bytes()).and_then(|()| out.flush()) {
            eprintln!("crab acp: cannot write to the client: {error}");
        }
    }

    /// Sends the client the notification `method` with `params`.
    pub(super) fn notify(&self, method: &str, params: Value) {
        self.send(&rpc::notification(method, params));
    }

    /// Sends the client the request `method` with `params` and waits for its answer: the result, or the error the client answered with.
    ///
    /// # Errors
    ///
    /// Fails with the client's own error, or when the connection ends before it answers.
    pub(super) async fn ask(&self, method: &str, params: Value) -> Answer {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (sender, answer) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, sender);
        self.send(&rpc::request(id, method, params));
        answer
            .await
            .unwrap_or_else(|_| Err(RpcError::internal("the connection ended")))
    }

    /// Hands the client's answer `outcome` to the request sent under `id`; an id crab never sent, or already got an answer to, is ignored.
    pub(super) fn resolve(&self, id: &Value, outcome: Answer) {
        let Some(id) = id.as_u64() else {
            return;
        };
        let sender = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        if let Some(sender) = sender {
            let _ = sender.send(outcome);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// An answer reaches the request that awaits it, once, and an unknown id is ignored.
    #[tokio::test]
    async fn answers_reach_their_requests() {
        let connection = Connection::default();
        connection.resolve(&json!(99), Ok(json!(1)));
        connection.resolve(&json!("x"), Ok(json!(1)));
        let waiting = connection.ask("session/request_permission", json!({}));
        let answering = async {
            tokio::task::yield_now().await;
            connection.resolve(&json!(0), Ok(json!({"ok": true})));
            connection.resolve(&json!(0), Ok(json!({"ok": false})));
        };
        let (answer, ()) = tokio::join!(waiting, answering);
        assert_eq!(answer, Ok(json!({"ok": true})));
    }
}
