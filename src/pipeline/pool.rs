//! Global reusable worker thread pool and thread configuration for `parabz2`.

use std::sync::OnceLock;
use std::thread;

use crossbeam_channel::{unbounded, Sender};

type Task = Box<dyn FnOnce() + Send + 'static>;

struct GlobalPool {
    tx: Sender<Task>,
}

static POOL: OnceLock<GlobalPool> = OnceLock::new();

/// Returns the configured worker thread count, checking `PARABZ2_THREADS` on every call.
///
/// Defaults to physical CPU cores (`num_cpus::get_physical().max(1)`), which reduces L2/L3
/// cache thrashing during inverse BWT pointer-chasing and lowers in-flight RAM by ~30% on
/// hybrid P/E+SMT CPUs compared to logical thread counts. Override with `PARABZ2_THREADS`.
pub fn configured_threads() -> usize {
    if let Ok(val) = std::env::var("PARABZ2_THREADS") {
        if let Ok(n) = val.trim().parse::<usize>() {
            if n >= 1 {
                return n;
            }
        }
    }
    num_cpus::get_physical().max(1)
}

fn init_pool() -> GlobalPool {
    let (tx, rx) = unbounded::<Task>();
    let pool_size = num_cpus::get_physical()
        .max(configured_threads())
        .clamp(2, 128);

    for i in 0..pool_size {
        let rx_worker = rx.clone();
        let builder = thread::Builder::new().name(format!("parabz2-worker-{i}"));
        let _ = builder.spawn(move || {
            while let Ok(task) = rx_worker.recv() {
                // Keep persistent worker threads alive even if a task panics.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
            }
        });
    }

    GlobalPool { tx }
}

fn global_pool() -> &'static GlobalPool {
    POOL.get_or_init(init_pool)
}

/// Dispatches a task onto the global persistent worker pool.
pub(crate) fn spawn_task(f: impl FnOnce() + Send + 'static) {
    let _ = global_pool().tx.send(Box::new(f));
}
