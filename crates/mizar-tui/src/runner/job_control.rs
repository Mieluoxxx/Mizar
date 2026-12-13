//! Unix 作业控制信号监听：在 SIGTSTP / SIGTTIN / SIGTTOU 挂起前清理终端模式，
//! 并在 SIGCONT 重回前台后触发 Raw Mode、输入协议与全屏缓冲重建。

#[cfg(unix)]
use std::task::{Context, Poll, Waker};

#[cfg(unix)]
use tokio::signal::unix::{Signal, SignalKind, signal};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum JobControlEvent {
    Stop(i32),
    Continue,
}

#[cfg(unix)]
pub(super) fn signal_name(sig: i32) -> &'static str {
    match sig {
        libc::SIGTSTP => "SIGTSTP",
        libc::SIGTTIN => "SIGTTIN",
        libc::SIGTTOU => "SIGTTOU",
        libc::SIGCONT => "SIGCONT",
        libc::SIGSTOP => "SIGSTOP",
        _ => "UNKNOWN",
    }
}

#[cfg(not(unix))]
pub(super) fn signal_name(_sig: i32) -> &'static str {
    "UNKNOWN"
}

#[cfg(unix)]
pub(super) struct JobControl {
    sigtstp: Option<Signal>,
    sigttin: Option<Signal>,
    sigttou: Option<Signal>,
    sigcont: Option<Signal>,
}

#[cfg(unix)]
impl JobControl {
    pub(super) fn install() -> Self {
        let reg = |sig| signal(SignalKind::from_raw(sig)).ok();
        Self {
            sigtstp: reg(libc::SIGTSTP),
            sigttin: reg(libc::SIGTTIN),
            sigttou: reg(libc::SIGTTOU),
            sigcont: reg(libc::SIGCONT),
        }
    }

    async fn wait_opt(sig: &mut Option<Signal>) {
        match sig {
            Some(s) => {
                if s.recv().await.is_none() {
                    std::future::pending::<()>().await;
                }
            }
            None => std::future::pending::<()>().await,
        }
    }

    pub(super) async fn recv_stop(&mut self) {
        tokio::select! {
            _ = Self::wait_opt(&mut self.sigtstp) => {}
            _ = Self::wait_opt(&mut self.sigttin) => {}
            _ = Self::wait_opt(&mut self.sigttou) => {}
        }
    }

    pub(super) async fn next_event(&mut self) -> JobControlEvent {
        tokio::select! {
            _ = Self::wait_opt(&mut self.sigtstp) => JobControlEvent::Stop(libc::SIGTSTP),
            _ = Self::wait_opt(&mut self.sigttin) => JobControlEvent::Stop(libc::SIGTTIN),
            _ = Self::wait_opt(&mut self.sigttou) => JobControlEvent::Stop(libc::SIGTTOU),
            _ = Self::wait_opt(&mut self.sigcont) => JobControlEvent::Continue,
        }
    }

    fn drain_signal(sig: &mut Option<Signal>) {
        if let Some(s) = sig {
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            while matches!(s.poll_recv(&mut cx), Poll::Ready(Some(()))) {}
        }
    }

    pub(super) fn drain_pending(&mut self) {
        Self::drain_signal(&mut self.sigtstp);
        Self::drain_signal(&mut self.sigttin);
        Self::drain_signal(&mut self.sigttou);
        Self::drain_signal(&mut self.sigcont);
    }

    /// 排空重复挂起信号后以不可捕获的 SIGSTOP 暂停当前进程；待 SIGCONT 唤醒后清理过期信号。
    pub(super) fn stop_self(&mut self) {
        Self::drain_signal(&mut self.sigtstp);
        Self::drain_signal(&mut self.sigttin);
        Self::drain_signal(&mut self.sigttou);
        // SAFETY: 向当前进程发送 SIGSTOP，将终端控制权交还父 Shell，同时保留 tokio::signal
        // 对后续 SIGTSTP / SIGTTIN / SIGTTOU / SIGCONT 的持续监听。
        unsafe {
            libc::raise(libc::SIGSTOP);
        }
        self.drain_pending();
    }
}

#[cfg(not(unix))]
pub(super) struct JobControl;

#[cfg(not(unix))]
impl JobControl {
    pub(super) fn install() -> Self {
        Self
    }

    pub(super) async fn recv_stop(&mut self) {
        std::future::pending().await
    }

    pub(super) async fn next_event(&mut self) -> JobControlEvent {
        std::future::pending().await
    }

    pub(super) fn drain_pending(&mut self) {}

    pub(super) fn stop_self(&mut self) {}
}
