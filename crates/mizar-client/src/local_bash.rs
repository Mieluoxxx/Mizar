use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use mizar_client_core::{ClientEvent, LocalBashOutput};
use mizar_session::{Session, SessionEvent};
use mizar_tools_coding::bash::execute_bash_process;
use tokio_util::sync::CancellationToken;

static LOCAL_BASH_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn next_local_bash_call_id() -> String {
    let seq = LOCAL_BASH_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("local-bash-{seq}")
}

pub async fn execute_local_bash_for_session<F>(
    session: &Arc<Session>,
    call_id: String,
    command: String,
    (cwd, managed_bins): (&Path, bool),
    exclude_from_context: bool,
    cancel: CancellationToken,
    on_preview: F,
) -> ClientEvent
where
    F: FnMut(&str) + Send + 'static,
{
    let res = execute_bash_process(&command, cwd, None, cancel, on_preview, managed_bins).await;

    let (session_out, exit_code, cancelled) = match &res {
        Ok(out) => (out.session_output(), out.exit_code, out.cancelled),
        Err(err) => (err.clone(), Some(1), false),
    };
    session.append(SessionEvent::BashExecution {
        command: command.clone(),
        output: session_out.clone(),
        exit_code,
        cancelled,
        exclude_from_context,
    });

    let payload = res.map(|out| LocalBashOutput {
        display: out.display,
        session_output: session_out,
        exit_code: out.exit_code,
        cancelled: out.cancelled,
        timed_out: out.timed_out,
    });

    ClientEvent::LocalBashFinished {
        call_id,
        command,
        exclude_from_context,
        output: payload,
    }
}
