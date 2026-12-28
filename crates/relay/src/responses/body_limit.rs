//! One policy per client request. HTTP listeners and WebSocket connections share
//! the same ledger. Never hold the scheduler lock while sampling host memory.
use crate::error::{Error, Result};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

const MIB: u64 = 1024 * 1024;
const STEP: u64 = 64 * 1024;
const COPIES: u64 = 3;

#[derive(Clone, Debug, Default)]
pub(crate) struct RequestMemory(Arc<Mutex<Pool>>);

#[derive(Debug, Default)]
struct Pool {
    sample: Option<(Instant, u64)>,
    reserved: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct RequestLimit {
    mib: u32,
    charge: Option<Arc<Charge>>,
}

#[derive(Debug)]
struct Charge {
    memory: RequestMemory,
    bytes: AtomicU64,
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.memory.0.lock().unwrap().reserved -= *self.bytes.get_mut();
    }
}

impl RequestMemory {
    pub(crate) fn begin(&self, mib: u32) -> RequestLimit {
        RequestLimit {
            mib,
            charge: (mib == 0).then(|| {
                Arc::new(Charge {
                    memory: self.clone(),
                    bytes: AtomicU64::new(0),
                })
            }),
        }
    }
}

impl RequestLimit {
    pub(crate) fn from_request(extensions: &axum::http::Extensions) -> Self {
        extensions
            .get::<crate::execution::RequestContext>()
            .and_then(|context| context.body_limit.clone())
            .expect("Responses authorization sets the request body policy")
    }

    // Fixed limits concern the client message only. In adaptive mode also
    // reserve the replay working set before materializing any cached fields.
    pub(super) fn reserve_replay(&self, bytes: usize) -> Result<()> {
        if let Some(charge) = &self.charge {
            let body = charge.bytes.load(Ordering::Relaxed) / COPIES;
            self.check(body.saturating_add(bytes as u64))?;
        }
        Ok(())
    }

    // Called for Content-Length, wire bytes and decoded bytes. The same request
    // pays for its high-water mark once, even if the request context is cloned.
    pub(crate) fn check(&self, size: u64) -> Result<()> {
        let Some(charge) = &self.charge else {
            return if size > u64::from(self.mib) * MIB {
                Err(Error::new(
                    "PAYLOAD_TOO_LARGE",
                    &format!(
                        "请求体超过 {} MiB 上限，传输和解压后的大小都须在上限内。",
                        self.mib
                    ),
                ))
            } else {
                Ok(())
            };
        };
        let pressure = || {
            Error::new(
                "REQUEST_MEMORY_PRESSURE",
                "当前可用内存不足以接收此请求，请稍后重试或减小请求体。",
            )
        };
        let needed = size
            .div_ceil(STEP)
            .checked_mul(STEP * COPIES)
            .ok_or_else(pressure)?;
        if needed <= charge.bytes.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut pool = charge.memory.0.lock().unwrap();
        let current = charge.bytes.load(Ordering::Relaxed);
        if needed <= current {
            return Ok(());
        }
        let available = match pool.sample {
            Some((at, available)) if at.elapsed() < Duration::from_millis(250) => available,
            _ => {
                let available = available_memory().ok_or_else(|| {
                    Error::new(
                        "REQUEST_MEMORY_PRESSURE",
                        "暂时无法检测可用内存，请稍后重试或配置固定请求体上限。",
                    )
                })?;
                pool.sample = Some((Instant::now(), available));
                available
            }
        };
        // Leave half the available memory for native processes, output and
        // unrelated system work. A request only acquires the additional bytes.
        let total = pool
            .reserved
            .checked_add(needed - current)
            .ok_or_else(pressure)?;
        if total > available / 2 {
            return Err(pressure());
        }
        pool.reserved = total;
        charge.bytes.store(needed, Ordering::Relaxed);
        Ok(())
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn available_memory() -> Option<u64> {
    use std::sync::OnceLock;
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    // Keep one send right for the process. Older kernels may return only
    // a prefix of the SDK record, measured in natural_t units.
    #[allow(deprecated)] // libc still provides this Mach binding on macOS.
    let host = *HOST.get_or_init(|| unsafe { libc::mach_host_self() });
    let mut stats = std::mem::MaybeUninit::<libc::vm_statistics64>::zeroed();
    let mut count = libc::HOST_VM_INFO64_COUNT;
    let status = unsafe {
        libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            stats.as_mut_ptr().cast(),
            &mut count,
        )
    };
    let required = std::mem::offset_of!(libc::vm_statistics64, external_page_count)
        + size_of::<libc::natural_t>();
    if status != libc::KERN_SUCCESS || (count as usize) * size_of::<libc::natural_t>() < required {
        return None;
    }
    // All fields are integers and the unwritten tail remains zeroed.
    let stats = unsafe { stats.assume_init() };
    let page_size = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    // Only count the reclaimable part of inactive pages.
    let pages = u64::from(stats.free_count)
        + u64::from(stats.inactive_count.min(stats.external_page_count));
    pages.checked_mul(page_size)
}

#[cfg(windows)]
pub(crate) fn available_memory() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut info = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // The API writes to the initialized structure and returns zero on failure.
    (unsafe { GlobalMemoryStatusEx(&mut info) } != 0).then_some(
        info.ullAvailPhys
            .min(info.ullAvailPageFile)
            .min(info.ullAvailVirtual),
    )
}

#[cfg(target_os = "linux")]
pub(crate) fn available_memory() -> Option<u64> {
    use std::fs::read_to_string;
    let mut available = read_to_string("/proc/meminfo")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)?;
    // A container may have less headroom than the host.
    for (limit, usage) in [
        ("/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/memory.current"),
        (
            "/sys/fs/cgroup/memory/memory.limit_in_bytes",
            "/sys/fs/cgroup/memory/memory.usage_in_bytes",
        ),
    ] {
        if let Some(max) = read_to_string(limit)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
        {
            let used = read_to_string(usage).ok()?.trim().parse::<u64>().ok()?;
            available = available.min(max.saturating_sub(used));
        }
    }
    Some(available)
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
pub(crate) fn available_memory() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_mode_includes_the_boundary_and_does_not_charge_the_pool() {
        let pool = RequestMemory::default();
        let limit = pool.begin(128);
        limit.check(128 * MIB).unwrap();
        let error = limit.check(128 * MIB + 1).unwrap_err();
        assert_eq!(error.code, "PAYLOAD_TOO_LARGE");
        assert!(error.message.contains("128 MiB"));
        assert_eq!(pool.0.lock().unwrap().reserved, 0);
    }

    #[test]
    fn replay_reserves_space_on_top_of_the_message_only_in_adaptive_mode() {
        let pool = RequestMemory::default();
        pool.0.lock().unwrap().sample = Some((Instant::now(), 12 * MIB));
        pool.begin(1).reserve_replay(2 * MIB as usize).unwrap();
        let limit = pool.begin(0);
        limit.check(MIB).unwrap();
        assert_eq!(
            limit.reserve_replay(2 * MIB as usize).unwrap_err().code,
            "REQUEST_MEMORY_PRESSURE"
        );
        assert_eq!(pool.0.lock().unwrap().reserved, 3 * MIB);
        limit.reserve_replay(MIB as usize).unwrap();
        assert_eq!(pool.0.lock().unwrap().reserved, 6 * MIB);
        drop(limit);
        assert_eq!(pool.0.lock().unwrap().reserved, 0);
    }

    #[test]
    fn dynamic_requests_share_capacity_and_release_on_last_drop() {
        let pool = RequestMemory::default();
        let sample = |bytes| pool.0.lock().unwrap().sample = Some((Instant::now(), bytes));
        sample(12 * MIB);
        let first = pool.begin(0);
        let queued = first.clone();
        first.check(MIB).unwrap();
        queued.check(MIB / 2).unwrap();
        let second = pool.begin(0);
        second.check(MIB).unwrap();
        drop(first);
        assert_eq!(
            second.check(MIB + 1).unwrap_err().code,
            "REQUEST_MEMORY_PRESSURE"
        );
        assert_eq!(pool.0.lock().unwrap().reserved, 6 * MIB);
        drop(queued);
        second.check(2 * MIB).unwrap();
        sample(6 * MIB);
        assert!(pool.begin(0).check(1).is_err());
        drop(second);
        assert_eq!(pool.0.lock().unwrap().reserved, 0);
        sample(2048 * MIB);
        pool.begin(0).check(256 * MIB).unwrap();
        assert!(pool.begin(0).check(u64::MAX).is_err());
    }

    #[tokio::test]
    async fn expansion_pressure_is_retryable_and_cancelled_uploads_release_space() {
        use crate::responses::read_body;
        use axum::body::{Body, Bytes};

        let pool = RequestMemory::default();
        // Freeze the sample so this test never relies on the machine's free RAM.
        pool.0.lock().unwrap().sample =
            Some((Instant::now() + Duration::from_secs(30), STEP * COPIES * 2));
        let expanded = vec![b' '; STEP as usize + 1];
        let zipped = zstd::stream::encode_all(&expanded[..], 1).unwrap();
        let error = read_body(Body::from(zipped), "zstd", pool.begin(0))
            .await
            .unwrap_err();
        assert_eq!(error.code, "REQUEST_MEMORY_PRESSURE");
        let response = crate::client_api::client_error(error);
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(response.headers()["retry-after"], "1");
        assert_eq!(pool.0.lock().unwrap().reserved, 0);

        let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(1);
        let upload = Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx));
        let job = tokio::spawn(read_body(upload, "", pool.begin(0)));
        tx.send(Ok(Bytes::from_static(b"{"))).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while pool.0.lock().unwrap().reserved == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(pool.begin(0).check(1).is_err());
        job.abort();
        tokio::time::timeout(Duration::from_secs(2), async {
            while pool.0.lock().unwrap().reserved != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        pool.begin(0).check(1).unwrap();
    }

    #[test]
    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    fn host_memory_can_be_sampled() {
        assert!(available_memory().is_some());
    }

    #[test]
    fn concurrent_ten_image_turns_reserve_encoded_bytes_until_the_last_owner_drops() {
        let pool = RequestMemory::default();
        pool.0.lock().unwrap().sample = Some((Instant::now(), 512 * MIB));
        let body = 10 * ((2 * MIB).div_ceil(3) * 4 + 64);
        let mut active = vec![];
        for _ in 0..3 {
            let turn = pool.begin(0);
            turn.check(body).unwrap();
            active.push(turn);
        }
        let fourth = pool.begin(0);
        assert_eq!(
            fourth.check(body).unwrap_err().code,
            "REQUEST_MEMORY_PRESSURE"
        );
        let queued = active[0].clone();
        active.remove(0);
        assert!(fourth.check(body).is_err());
        drop(queued);
        fourth.check(body).unwrap();
        drop(active);
        drop(fourth);
        assert_eq!(pool.0.lock().unwrap().reserved, 0);
    }
}
