//! Language Server for `koke`: publishes `koke-core` diagnostics for open Markdown documents and
//! offers their fixes as Quick Fix code actions, over stdio.

pub mod convert;
mod server;

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use tokio::sync::Notify;
use tower::Service;
use tower_lsp::jsonrpc::Request;
use tower_lsp::{LspService, Server};

use crate::server::Backend;

/// How the client ended the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitStatus {
    /// `exit` followed `shutdown`, or the client closed stdin.
    Clean,
    /// `exit` arrived before `shutdown`, which LSP says ends the server with status 1.
    ExitedWithoutShutdown,
}

/// Serves the Language Server Protocol on stdin and stdout until the client sends `exit` or
/// closes stdin.
///
/// Builds its own Tokio runtime, so callers stay synchronous. Nothing else may write to stdout
/// while it runs.
///
/// # Errors
///
/// Returns an error when the Tokio runtime cannot start.
pub fn run_stdio() -> io::Result<ExitStatus> {
    let runtime = tokio::runtime::Builder::new_multi_thread().build()?;
    let exit = Arc::new(Notify::new());
    let exited_without_shutdown = Arc::new(AtomicBool::new(false));
    runtime.block_on(async {
        let (service, socket) = LspService::new(Backend::new);
        let service = NotifyOnExit {
            inner: service,
            exit: Arc::clone(&exit),
            shutdown_received: Arc::new(AtomicBool::new(false)),
            exited_without_shutdown: Arc::clone(&exited_without_shutdown),
        };
        tokio::select! {
            () = Server::new(tokio::io::stdin(), tokio::io::stdout(), socket).serve(service) => {}
            () = exit.notified() => {}
        }
    });
    // The stdin reader blocks a runtime thread that cannot be cancelled, and the client may
    // keep stdin open after `exit`, so do not wait for it.
    runtime.shutdown_background();
    Ok(if exited_without_shutdown.load(Ordering::Acquire) {
        ExitStatus::ExitedWithoutShutdown
    } else {
        ExitStatus::Clean
    })
}

/// Forwards to the LSP service and signals `exit` as soon as it arrives. `tower-lsp` 0.20 checks
/// for `exit` only before handling the next message, so its stdin loop otherwise keeps reading
/// until the client sends another message or closes stdin.
struct NotifyOnExit<S> {
    inner: S,
    exit: Arc<Notify>,
    shutdown_received: Arc<AtomicBool>,
    exited_without_shutdown: Arc<AtomicBool>,
}

impl<S: Service<Request>> Service<Request> for NotifyOnExit<S> {
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request) -> S::Future {
        let exiting = match request.method() {
            "shutdown" => {
                self.shutdown_received.store(true, Ordering::Release);
                false
            }
            "exit" => {
                if !self.shutdown_received.load(Ordering::Acquire) {
                    self.exited_without_shutdown.store(true, Ordering::Release);
                }
                true
            }
            _ => false,
        };
        let response = self.inner.call(request);
        if exiting {
            self.exit.notify_one();
        }
        response
    }
}
