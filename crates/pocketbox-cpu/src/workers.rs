//! Reuse the host thread of a finished guest task within a single VM.
//! A sleeping guest task still owns its stack and is never available here.

use std::sync::{Mutex, mpsc};

pub type Task = Box<dyn FnOnce() + Send>;

/// The VM already limits all live workers, including these idle ones.
pub struct IdleWorkers(Mutex<Option<Vec<mpsc::SyncSender<Task>>>>);

impl Default for IdleWorkers {
    fn default() -> Self {
        Self(Mutex::new(Some(Vec::new())))
    }
}

impl IdleWorkers {
    pub fn close(&self) {
        self.0.lock().unwrap().take();
    }

    pub fn dispatch(&self, task: Task) -> Result<(), Task> {
        let tx = self.0.lock().unwrap().as_mut().and_then(Vec::pop);
        match tx {
            Some(tx) => tx.send(task).map_err(|err| err.0),
            None => Err(task),
        }
    }

    /// Called on a sandboxed worker. Only an empty stack and the thread's
    /// runtime resources survive between calls. Each task owns a new Store.
    pub fn run(&self, mut task: Task, limit: usize) {
        loop {
            task();
            crate::rest();
            let (tx, rx) = mpsc::sync_channel(1);
            {
                let mut guard = self.0.lock().unwrap();
                let Some(idle) = guard.as_mut() else { return };
                if idle.len() >= limit {
                    return;
                }
                idle.push(tx);
            }
            match rx.recv() {
                Ok(next) => task = next,
                Err(_) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Arc, thread, time::Duration};

    #[test]
    fn reuse_only_after_return_and_close_on_shutdown() {
        let pool = Arc::new(IdleWorkers::default());
        let (ready, started) = mpsc::channel();
        let (resume, parked) = mpsc::channel();
        let other = pool.clone();
        let handle = thread::spawn(move || {
            other.run(
                Box::new(move || {
                    ready.send(()).unwrap();
                    parked.recv().unwrap();
                }),
                1,
            );
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(pool.dispatch(Box::new(|| panic!("busy"))).is_err());
        resume.send(()).unwrap();

        let (send, recv) = mpsc::channel();
        let mut job: Task = Box::new(move || send.send(thread::current().id()).unwrap());
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while let Err(unclaimed) = pool.dispatch(job) {
            assert!(std::time::Instant::now() < end);
            job = unclaimed;
            thread::yield_now();
        }
        assert_eq!(
            recv.recv_timeout(Duration::from_secs(5)).unwrap(),
            handle.thread().id()
        );
        pool.close();
        handle.join().unwrap();
        assert!(pool.dispatch(Box::new(|| panic!("closed"))).is_err());
    }

    #[test]
    fn shutdown_during_a_task_does_not_park_it() {
        let pool = IdleWorkers::default();
        pool.close();
        pool.run(Box::new(|| {}), 1);
        assert!(pool.dispatch(Box::new(|| panic!("closed"))).is_err());
    }
}
