//! Workers that can launch external image decoders. Keep their lifetimes tied
//! to the app, including tray restart and early returns from the event loop.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct ImageWorkers {
    cancel: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

impl ImageWorkers {
    pub(super) fn spawn(&mut self, name: &str, work: impl FnOnce(&AtomicBool) + Send + 'static) -> std::io::Result<()> {
        self.handles.retain(|h| !h.is_finished());
        let cancel = self.cancel.clone();
        let handle = thread::Builder::new().name(name.into()).spawn(move || work(&cancel))?;
        self.handles.push(handle);
        Ok(())
    }
}

impl Drop for ImageWorkers {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        // One shared deadline, even if several thumbnails/copies are in flight.
        // Rust cannot interrupt a thread blocked in file I/O or a pure-Rust codec.
        // For that case, the decoder's parent-death signal and next-start cleanup
        // do not depend on a destructor running in that thread.
        let deadline = Instant::now() + Duration::from_millis(500);
        while self.handles.iter().any(|h| !h.is_finished()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        for h in self.handles.drain(..).filter(JoinHandle::is_finished) {
            let _ = h.join();
        }
    }
}
