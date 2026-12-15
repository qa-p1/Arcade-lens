//! Windows: a thread that pumps window messages and runs jobs for its owner.
//!
//! Global hotkeys and the tray icon get their events as window messages on the
//! thread that created them. Lens's resident blocks its main thread on a
//! channel, so anything Win32 lives on one of these threads instead.

use std::sync::mpsc::{channel, Receiver, Sender};

use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PeekMessageW, PostThreadMessageW, TranslateMessage, MSG, PM_NOREMOVE, WM_APP, WM_QUIT,
};

type Job = Box<dyn FnOnce() + Send>;

/// Wakes the loop to run queued jobs.
const WM_APP_RUN: u32 = WM_APP + 0x31;

/// Called on the thread for each thread message (no window) other than the
/// thread's own, e.g. `WM_HOTKEY` from `RegisterHotKey(NULL, …)`.
pub type OnThreadMessage = Box<dyn Fn(u32, usize) + Send>;

pub struct MsgThread {
    id: u32,
    jobs: Sender<Job>,
}

impl MsgThread {
    pub fn start(name: &str, on_message: Option<OnThreadMessage>) -> Result<MsgThread, String> {
        let (jobs, rx) = channel::<Job>();
        let (ready_tx, ready_rx) = channel();
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                // SAFETY: plain Win32 calls on this thread's own queue.
                unsafe {
                    let mut msg = std::mem::zeroed::<MSG>();
                    // Creates the queue before anyone posts to it.
                    PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
                    let _ = ready_tx.send(GetCurrentThreadId());
                    while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                        if msg.hwnd.is_null() {
                            if msg.message != WM_APP_RUN {
                                if let Some(f) = &on_message {
                                    f(msg.message, msg.wParam);
                                }
                            }
                        } else {
                            TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        // A modal loop (an open tray menu) drops thread messages, so jobs are drained after
                        // every message, not only on their own wake-up.
                        run_jobs(&rx);
                    }
                    run_jobs(&rx);
                }
            })
            .map_err(|e| e.to_string())?;
        let id = ready_rx.recv().map_err(|_| format!("{name} thread didn't start"))?;
        Ok(MsgThread { id, jobs })
    }

    /// Runs `f` on the thread without waiting.
    pub fn post(&self, f: impl FnOnce() + Send + 'static) {
        if self.jobs.send(Box::new(f)).is_ok() {
            // SAFETY: posting to a thread we started.
            unsafe {
                PostThreadMessageW(self.id, WM_APP_RUN, 0, 0);
            }
        }
    }

    /// Runs `f` on the thread and waits for its result. Never call it from the thread itself.
    pub fn run<R: Send + 'static>(&self, f: impl FnOnce() -> R + Send + 'static) -> Option<R> {
        let (tx, rx) = channel();
        self.post(move || {
            let _ = tx.send(f());
        });
        rx.recv().ok()
    }
}

impl Drop for MsgThread {
    fn drop(&mut self) {
        // SAFETY: posting to a thread we started; it ends its loop and exits.
        unsafe {
            PostThreadMessageW(self.id, WM_QUIT, 0, 0);
        }
    }
}

fn run_jobs(rx: &Receiver<Job>) {
    while let Ok(job) = rx.try_recv() {
        job();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_jobs_on_its_thread_and_delivers_thread_messages() {
        let (seen_tx, seen_rx) = channel();
        let seen_tx = std::sync::Mutex::new(seen_tx);
        let t = MsgThread::start(
            "lens-test",
            Some(Box::new(move |msg, w| {
                let _ = seen_tx.lock().unwrap().send((msg, w));
            })),
        )
        .unwrap();
        let name = t.run(|| std::thread::current().name().map(String::from)).unwrap();
        assert_eq!(name.as_deref(), Some("lens-test"));
        // SAFETY: posting to the test thread.
        unsafe { PostThreadMessageW(t.id, WM_APP + 0x40, 7, 0) };
        assert_eq!(seen_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), (WM_APP + 0x40, 7));
    }
}
