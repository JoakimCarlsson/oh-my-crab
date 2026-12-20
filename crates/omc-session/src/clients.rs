//! The text files and terminals a client serves: each question goes to it as an event under a ticket, and its answer comes back as a command under the same ticket.

use std::time::Duration;

use async_trait::async_trait;
use omc_tools::{CLIENT_WAIT, FileService, TerminalService};
use omc_wire::{
    Event, FileAnswer, FileAsk, FileRequest, TerminalAnswer, TerminalAsk, TerminalRequest,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::tickets::Tickets;

/// The text files the client serves: each question goes to it as an [`Event::File`] and is answered by a [`omc_wire::Command::File`] under the same ticket.
#[derive(Debug)]
pub(crate) struct ClientFiles {
    /// Where the questions go.
    out: UnboundedSender<Event>,
    /// The questions still waiting for an answer.
    tickets: Tickets<FileAnswer>,
}

impl ClientFiles {
    /// Files asked of the client through `out`.
    pub(crate) fn new(out: UnboundedSender<Event>) -> Self {
        Self {
            out,
            tickets: Tickets::new(),
        }
    }

    /// Takes the client's `answer` to the question under `ticket`; an answer nobody waits for any more is dropped.
    pub(crate) fn answer(&self, ticket: u64, answer: FileAnswer) {
        self.tickets.answer(ticket, answer);
    }
}

#[async_trait]
impl FileService for ClientFiles {
    /// Asks the client `ask` and waits [`CLIENT_WAIT`] for its answer.
    async fn ask(&self, ask: FileAsk) -> Option<FileAnswer> {
        self.tickets
            .ask(
                |ticket| {
                    self.out
                        .send(Event::File(FileRequest { ticket, ask }))
                        .is_ok()
                },
                CLIENT_WAIT,
            )
            .await
    }
}

/// The terminals the client runs: each question goes to it as an [`Event::Terminal`] and is answered by a [`omc_wire::Command::Terminal`] under the same ticket.
#[derive(Debug)]
pub(crate) struct ClientTerminals {
    /// Where the questions go.
    out: UnboundedSender<Event>,
    /// The questions still waiting for an answer.
    tickets: Tickets<TerminalAnswer>,
}

impl ClientTerminals {
    /// Terminals asked of the client through `out`.
    pub(crate) fn new(out: UnboundedSender<Event>) -> Self {
        Self {
            out,
            tickets: Tickets::new(),
        }
    }

    /// Takes the client's `answer` to the question under `ticket`; an answer nobody waits for any more is dropped.
    pub(crate) fn answer(&self, ticket: u64, answer: TerminalAnswer) {
        self.tickets.answer(ticket, answer);
    }
}

#[async_trait]
impl TerminalService for ClientTerminals {
    /// Asks the client `ask` and waits up to `patience` for its answer.
    async fn ask(&self, ask: TerminalAsk, patience: Duration) -> Option<TerminalAnswer> {
        self.tickets
            .ask(
                |ticket| {
                    self.out
                        .send(Event::Terminal(TerminalRequest { ticket, ask }))
                        .is_ok()
                },
                patience,
            )
            .await
    }
}
