//! Language Server for `koke`: publishes `koke-core` diagnostics for open Markdown documents and
//! offers their fixes as Quick Fix code actions, over stdio.

pub mod convert;
mod server;

use std::io;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::sync::Notify;
use tower::Service;
use tower_lsp::jsonrpc::Request;
use tower_lsp::{LspService, Server};

use crate::server::Backend;

/// Serves the Language Server Protocol on stdin and stdout until the client sends `exit` or
/// closes stdin.
///
/// Builds its own Tokio runtime, so callers stay synchronous. Nothing else may write to stdout
/// while it runs.
///
/// # Errors
///
/// Returns an error when the Tokio runtime cannot start.
pub fn run_stdio() -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread().build()?;
    runtime.block_on(async {
        let (service, socket) = LspService::new(Backend::new);
        let exit = Arc::new(Notify::new());
        let service = NotifyOnExit {
            inner: service,
            exit: Arc::clone(&exit),
        };
        tokio::select! {
            () = Server::new(tokio::io::stdin(), tokio::io::stdout(), socket).serve(service) => {}
            () = exit.notified() => {}
        }
    });
    // The stdin reader blocks a runtime thread that cannot be cancelled, and the client may
    // keep stdin open after `exit`, so do not wait for it.
    runtime.shutdown_background();
    Ok(())
}

/// Forwards to the LSP service and signals `exit` as soon as it arrives. `tower-lsp` 0.20 checks
/// for `exit` only before handling the next message, so its stdin loop otherwise keeps reading
/// until the client sends another message or closes stdin.
struct NotifyOnExit<S> {
    inner: S,
    exit: Arc<Notify>,
}

impl<S: Service<Request>> Service<Request> for NotifyOnExit<S> {
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request) -> S::Future {
        let exiting = request.method() == "exit";
        let response = self.inner.call(request);
        if exiting {
            self.exit.notify_one();
        }
        response
    }
}
