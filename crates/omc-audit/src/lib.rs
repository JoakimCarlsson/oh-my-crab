//! Audits a project's dependencies.
//!
//! [`audit`] finds the lockfiles under a folder, checks every package version
//! they pin against the [OSV](https://osv.dev) vulnerability database, and
//! asks the registry of each direct dependency for its newest release.
//! [`Auditor`] keeps one folder audited: it audits it when started and again
//! whenever its lockfiles change, and hands each report to its caller.
//! Reports are kept on disk with the lockfiles they were made from: [`last`]
//! gives the kept one while those are unchanged, and [`refresh`] audits again
//! and keeps the result.
//!
//! Nothing here knows of agents or conversations: it is a plain library for
//! whatever shows the findings.

mod auditor;
mod cache;
mod lockfiles;
mod osv;
mod registries;
mod report;

pub use auditor::Auditor;
pub use cache::{last, refresh};
pub use lockfiles::Ecosystem;
pub use report::{Advisory, Outdated, Report, Vulnerable, audit};
