//! Linux approval-clock primitives. These are not connected to authorization.
//!
//! Boot IDs and namespace inode identities do not detect whole-machine snapshot
//! rollback or privileged manipulation. Namespace identities can be reused.
//! Trusted internal callers only. Future authorization must use SystemClock via
//! Deadline::start and Deadline::observe; injected sources are test-only.
//! Identity bracketing cannot detect a change that switches back between reads.
//! The final clock read is not atomically bound to the preceding identity read,
//! and neither the observation nor the later protected action is atomic.
// Remove this temporary allowance when the clock is wired into authorization.
#![allow(dead_code)]
use std::time::Duration;

/// Failure to establish a comparable, bounded clock observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClockError {
    Unavailable,
    Invalid,
    DomainChanged,
    Regressed,
    SamplingTooLong,
    Overflow,
    Expired,
}

/// A canonical Linux boot identifier. Debug output is deliberately suppressed.
#[derive(Clone, Copy, PartialEq, Eq)]
struct BootId([u8; 16]);

impl BootId {
    /// Parse the canonical lowercase UUID form without whitespace.
    fn parse(value: &str) -> Result<Self, ClockError> {
        let bytes = value.as_bytes();
        if bytes.len() != 36
            || [8, 13, 18, 23]
                .into_iter()
                .any(|index| bytes[index] != b'-')
        {
            return Err(ClockError::Invalid);
        }
        let mut result = [0u8; 16];
        let mut offset = 0;
        let mut high = None;
        for (index, byte) in bytes.iter().copied().enumerate() {
            if [8, 13, 18, 23].contains(&index) {
                continue;
            }
            let value = match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                _ => return Err(ClockError::Invalid),
            };
            if let Some(first) = high.take() {
                result[offset] = first * 16 + value;
                offset += 1;
            } else {
                high = Some(value);
            }
        }
        if offset != result.len() || high.is_some() || result.iter().all(|&byte| byte == 0) {
            return Err(ClockError::Invalid);
        }
        Ok(Self(result))
    }
}

/// Kernel namespace identity, scoped to the boot and the observed namespace filesystem.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ClockDomain {
    boot: BootId,
    namespace_device: u64,
    namespace_inode: u64,
}

impl ClockDomain {
    fn new(boot: BootId, namespace_device: u64, namespace_inode: u64) -> Result<Self, ClockError> {
        if namespace_inode == 0 {
            return Err(ClockError::Invalid);
        }
        Ok(Self {
            boot,
            namespace_device,
            namespace_inode,
        })
    }
}

/// Internal sampling interface; production uses only the fixed host source.
trait ClockSource {
    fn domain(&self) -> Result<ClockDomain, ClockError>;
    fn boottime_ns(&self) -> Result<u64, ClockError>;
}

/// A bracketing observation from a trusted internal source. Test sources can
/// synthesize these values; this type is not proof against an untrusted caller.
#[derive(Clone, Copy)]
struct ClockSample {
    domain: ClockDomain,
    earliest_ns: u64,
    latest_ns: u64,
}

/// Reject a stalled or suspended sampling operation rather than silently extending a TTL.
const MAX_SAMPLE_NS: u64 = 5_000_000_000;

fn sample(source: &impl ClockSource) -> Result<ClockSample, ClockError> {
    let before_domain = source.domain()?;
    let earliest_ns = source.boottime_ns()?;
    let middle_ns = source.boottime_ns()?;
    let before_final_domain_ns = source.boottime_ns()?;
    let after_domain = source.domain()?;
    if before_domain != after_domain {
        return Err(ClockError::DomainChanged);
    }
    // Account for time spent reading the final domain, including suspension.
    let latest_ns = source.boottime_ns()?;
    if middle_ns < earliest_ns
        || before_final_domain_ns < middle_ns
        || latest_ns < before_final_domain_ns
    {
        return Err(ClockError::Regressed);
    }
    let elapsed = latest_ns
        .checked_sub(earliest_ns)
        .ok_or(ClockError::Regressed)?;
    if elapsed > MAX_SAMPLE_NS {
        return Err(ClockError::SamplingTooLong);
    }
    Ok(ClockSample {
        domain: before_domain,
        earliest_ns,
        latest_ns,
    })
}

/// An in-memory deadline; persistence and authorization integration are not implemented.
pub(crate) struct Deadline {
    domain: ClockDomain,
    created_ns: u64,
    expires_ns: u64,
    last_ns: u64,
    invalidated: bool,
}

impl Deadline {
    pub(crate) fn start(ttl: Duration) -> Result<Self, ClockError> {
        Self::new(sample(&SystemClock)?, ttl)
    }

    fn new(created: ClockSample, ttl: Duration) -> Result<Self, ClockError> {
        let ttl_ns = u64::try_from(ttl.as_nanos()).map_err(|_| ClockError::Overflow)?;
        if ttl_ns == 0 {
            return Err(ClockError::Invalid);
        }
        let expires_ns = created
            .earliest_ns
            .checked_add(ttl_ns)
            .ok_or(ClockError::Overflow)?;
        if created.latest_ns >= expires_ns {
            return Err(ClockError::Expired);
        }
        Ok(Self {
            domain: created.domain,
            created_ns: created.earliest_ns,
            expires_ns,
            last_ns: created.latest_ns,
            invalidated: false,
        })
    }

    /// Advance the last observation even on expiry. Equality with the deadline is expired.
    fn check(&mut self, observed: ClockSample) -> Result<(), ClockError> {
        if self.invalidated {
            return Err(ClockError::Unavailable);
        }
        if observed.domain != self.domain {
            self.invalidated = true;
            return Err(ClockError::DomainChanged);
        }
        if observed.earliest_ns < self.last_ns || observed.earliest_ns < self.created_ns {
            self.invalidated = true;
            return Err(ClockError::Regressed);
        }
        self.last_ns = observed.latest_ns;
        if observed.latest_ns >= self.expires_ns {
            return Err(ClockError::Expired);
        }
        Ok(())
    }

    /// Sample and check together so a source failure also invalidates this deadline.
    pub(crate) fn observe(&mut self) -> Result<(), ClockError> {
        self.observe_source(&SystemClock)
    }

    fn observe_source(&mut self, source: &impl ClockSource) -> Result<(), ClockError> {
        let observed = match sample(source) {
            Ok(observed) => observed,
            Err(error) => {
                self.invalidated = true;
                return Err(error);
            }
        };
        self.check(observed)
    }
}

/// The fixed host source. No environment variable or configured path is consulted.
struct SystemClock;

#[cfg(target_os = "linux")]
mod linux {
    use super::{BootId, ClockDomain, ClockError, ClockSource, SystemClock};
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;

    fn namespace_inode(value: &str) -> Result<u64, ClockError> {
        let digits = value
            .strip_prefix("time:[")
            .and_then(|v| v.strip_suffix(']'))
            .ok_or(ClockError::Invalid)?;
        if digits.is_empty()
            || digits.len() > 20
            || !digits.bytes().all(|b| b.is_ascii_digit())
            || (digits.len() > 1 && digits.starts_with('0'))
        {
            return Err(ClockError::Invalid);
        }
        let inode = digits.parse::<u64>().map_err(|_| ClockError::Invalid)?;
        (inode != 0).then_some(inode).ok_or(ClockError::Invalid)
    }

    fn timespec_ns(seconds: i64, nanos: i64) -> Result<u64, ClockError> {
        if seconds < 0 || !(0..1_000_000_000).contains(&nanos) {
            return Err(ClockError::Invalid);
        }
        (seconds as u64)
            .checked_mul(1_000_000_000)
            .and_then(|value| value.checked_add(nanos as u64))
            .ok_or(ClockError::Overflow)
    }

    impl ClockSource for SystemClock {
        fn domain(&self) -> Result<ClockDomain, ClockError> {
            let mut bytes = Vec::new();
            std::fs::File::open("/proc/sys/kernel/random/boot_id")
                .map_err(|_| ClockError::Unavailable)?
                .take(38)
                .read_to_end(&mut bytes)
                .map_err(|_| ClockError::Unavailable)?;
            if bytes.len() != 37 || bytes.pop() != Some(b'\n') {
                return Err(ClockError::Invalid);
            }
            let boot =
                BootId::parse(std::str::from_utf8(&bytes).map_err(|_| ClockError::Invalid)?)?;
            let path = std::path::Path::new("/proc/self/ns/time");
            let target = std::fs::read_link(path).map_err(|_| ClockError::Unavailable)?;
            let inode = namespace_inode(target.to_str().ok_or(ClockError::Invalid)?)?;
            let meta = std::fs::metadata(path).map_err(|_| ClockError::Unavailable)?;
            if meta.ino() != inode {
                return Err(ClockError::DomainChanged);
            }
            ClockDomain::new(boot, meta.dev(), inode)
        }

        fn boottime_ns(&self) -> Result<u64, ClockError> {
            let mut result = std::mem::MaybeUninit::<libc::timespec>::uninit();
            // SAFETY: clock_gettime writes a timespec to the valid pointer on success.
            if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, result.as_mut_ptr()) } != 0 {
                return Err(ClockError::Unavailable);
            }
            // SAFETY: clock_gettime returned success and initialized the timespec.
            let result = unsafe { result.assume_init() };
            // libc time field types vary by target; retain checked conversions.
            #[allow(clippy::useless_conversion)]
            let seconds = i64::try_from(result.tv_sec).map_err(|_| ClockError::Overflow)?;
            #[allow(clippy::useless_conversion)]
            let nanos = i64::try_from(result.tv_nsec).map_err(|_| ClockError::Overflow)?;
            timespec_ns(seconds, nanos)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn strict_namespace_and_timespec() {
            assert_eq!(namespace_inode("time:[4026531834]"), Ok(4026531834));
            for invalid in [
                "time:[0]",
                "time:[01]",
                "time:[]",
                "mnt:[7]",
                "time:[7]\n",
                "time:[18446744073709551616]",
            ] {
                assert_eq!(namespace_inode(invalid), Err(ClockError::Invalid));
            }
            assert_eq!(timespec_ns(1, 2), Ok(1_000_000_002));
            assert_eq!(timespec_ns(-1, 0), Err(ClockError::Invalid));
            assert_eq!(timespec_ns(0, -1), Err(ClockError::Invalid));
            assert_eq!(timespec_ns(0, 1_000_000_000), Err(ClockError::Invalid));
            assert_eq!(timespec_ns(i64::MAX, 0), Err(ClockError::Overflow));
        }

        #[test]
        fn unprivileged_host_sampling_is_bounded_and_comparable() {
            let mut deadline = super::super::Deadline::start(std::time::Duration::from_secs(60))
                .expect("host clock unavailable");
            assert_eq!(deadline.observe(), Ok(()));
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl ClockSource for SystemClock {
    fn domain(&self) -> Result<ClockDomain, ClockError> {
        Err(ClockError::Unavailable)
    }
    fn boottime_ns(&self) -> Result<u64, ClockError> {
        Err(ClockError::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct Fixture {
        domains: RefCell<VecDeque<Result<ClockDomain, ClockError>>>,
        times: RefCell<VecDeque<Result<u64, ClockError>>>,
    }

    impl ClockSource for Fixture {
        fn domain(&self) -> Result<ClockDomain, ClockError> {
            self.domains
                .borrow_mut()
                .pop_front()
                .unwrap_or(Err(ClockError::Unavailable))
        }
        fn boottime_ns(&self) -> Result<u64, ClockError> {
            self.times
                .borrow_mut()
                .pop_front()
                .unwrap_or(Err(ClockError::Unavailable))
        }
    }

    fn domain(inode: u64) -> ClockDomain {
        ClockDomain::new(
            BootId::parse("12345678-1234-1234-1234-123456789abc").unwrap(),
            4,
            inode,
        )
        .unwrap()
    }

    fn fixture(first: ClockDomain, last: ClockDomain, times: [u64; 2]) -> Fixture {
        Fixture {
            domains: RefCell::new([Ok(first), Ok(last)].into()),
            times: RefCell::new([Ok(times[0]), Ok(times[1]), Ok(times[1]), Ok(times[1])].into()),
        }
    }

    fn observation(first: u64, last: u64) -> ClockSample {
        sample(&fixture(domain(8), domain(8), [first, last])).unwrap()
    }

    #[test]
    fn boot_id_is_canonical_and_nonzero() {
        assert!(BootId::parse("12345678-1234-1234-1234-123456789abc").is_ok());
        for value in [
            "",
            "00000000-0000-0000-0000-000000000000",
            "12345678-1234-1234-1234-123456789ABC",
            "12345678-1234-1234-1234-123456789abc\n",
            "123456781234-1234-1234-123456789abc",
            "12345678-1234-1234-1234-123456789abg",
        ] {
            assert!(matches!(BootId::parse(value), Err(ClockError::Invalid)));
        }
        assert!(matches!(
            ClockDomain::new(domain(8).boot, 4, 0),
            Err(ClockError::Invalid)
        ));
    }

    #[test]
    fn sample_rejects_failures_domain_change_regression_and_stalls() {
        let d = domain(8);
        assert!(matches!(
            sample(&fixture(d, domain(9), [10, 11])),
            Err(ClockError::DomainChanged)
        ));
        let other_boot = ClockDomain::new(
            BootId::parse("22345678-1234-1234-1234-123456789abc").unwrap(),
            4,
            8,
        )
        .unwrap();
        assert!(matches!(
            sample(&fixture(d, other_boot, [10, 11])),
            Err(ClockError::DomainChanged)
        ));
        assert!(matches!(
            sample(&fixture(d, d, [11, 10])),
            Err(ClockError::Regressed)
        ));
        assert!(matches!(
            sample(&fixture(d, d, [0, MAX_SAMPLE_NS + 1])),
            Err(ClockError::SamplingTooLong)
        ));
        let late = Fixture {
            domains: RefCell::new([Ok(d), Ok(d)].into()),
            times: RefCell::new(
                [Ok(0), Ok(1), Ok(MAX_SAMPLE_NS + 1), Ok(MAX_SAMPLE_NS + 1)].into(),
            ),
        };
        assert!(matches!(sample(&late), Err(ClockError::SamplingTooLong)));
        let backwards = Fixture {
            domains: RefCell::new([Ok(d), Ok(d)].into()),
            times: RefCell::new([Ok(10), Ok(12), Ok(11), Ok(11)].into()),
        };
        assert!(matches!(sample(&backwards), Err(ClockError::Regressed)));
        let unavailable = Fixture {
            domains: RefCell::new([Err(ClockError::Unavailable)].into()),
            times: RefCell::new(VecDeque::new()),
        };
        assert!(matches!(sample(&unavailable), Err(ClockError::Unavailable)));
        let clock_failure = Fixture {
            domains: RefCell::new([Ok(d)].into()),
            times: RefCell::new([Err(ClockError::Unavailable)].into()),
        };
        assert!(matches!(
            sample(&clock_failure),
            Err(ClockError::Unavailable)
        ));
    }

    #[test]
    fn switch_during_bracketed_boottime_read_is_rejected() {
        use std::cell::Cell;

        struct SwitchAtFinalRead(Cell<u8>);
        impl ClockSource for SwitchAtFinalRead {
            fn domain(&self) -> Result<ClockDomain, ClockError> {
                Ok(domain(if self.0.get() >= 3 { 9 } else { 8 }))
            }
            fn boottime_ns(&self) -> Result<u64, ClockError> {
                let next = self.0.get() + 1;
                self.0.set(next);
                Ok(u64::from(next))
            }
        }
        assert!(matches!(
            sample(&SwitchAtFinalRead(Cell::new(0))),
            Err(ClockError::DomainChanged)
        ));
        let mut deadline = Deadline::new(observation(0, 0), Duration::from_secs(1)).unwrap();
        assert_eq!(
            deadline.observe_source(&SwitchAtFinalRead(Cell::new(0))),
            Err(ClockError::DomainChanged)
        );
        assert_eq!(
            deadline.observe_source(&fixture(domain(8), domain(8), [1, 2])),
            Err(ClockError::Unavailable)
        );
    }

    #[test]
    fn final_domain_read_delay_is_included_in_deadline_and_sample_bound() {
        let d = domain(8);
        let delayed = |last: Result<u64, ClockError>| Fixture {
            domains: RefCell::new([Ok(d), Ok(d)].into()),
            times: RefCell::new([Ok(101), Ok(102), Ok(103), last].into()),
        };
        let mut deadline = Deadline::new(observation(100, 100), Duration::from_nanos(10)).unwrap();
        assert_eq!(
            deadline.observe_source(&delayed(Ok(110))),
            Err(ClockError::Expired)
        );
        assert_eq!(
            deadline.observe_source(&fixture(d, d, [110, 111])),
            Err(ClockError::Expired)
        );

        assert!(matches!(
            sample(&delayed(Ok(102))),
            Err(ClockError::Regressed)
        ));
        assert!(matches!(
            sample(&delayed(Ok(101 + MAX_SAMPLE_NS + 1))),
            Err(ClockError::SamplingTooLong)
        ));
        let mut deadline = Deadline::new(observation(100, 100), Duration::from_nanos(10)).unwrap();
        assert_eq!(
            deadline.observe_source(&delayed(Err(ClockError::Unavailable))),
            Err(ClockError::Unavailable)
        );
        assert_eq!(
            deadline.observe_source(&delayed(Ok(104))),
            Err(ClockError::Unavailable)
        );
    }

    #[test]
    fn deadline_is_conservative_and_expiry_is_exclusive() {
        let mut deadline = Deadline::new(observation(100, 102), Duration::from_nanos(10)).unwrap();
        assert_eq!(deadline.check(observation(102, 109)), Ok(()));
        assert_eq!(
            deadline.check(observation(109, 110)),
            Err(ClockError::Expired)
        );
        assert_eq!(
            deadline.check(observation(110, 111)),
            Err(ClockError::Expired)
        );
        assert!(matches!(
            Deadline::new(observation(100, 102), Duration::ZERO),
            Err(ClockError::Invalid)
        ));
        assert!(matches!(
            Deadline::new(observation(100, 102), Duration::from_nanos(2)),
            Err(ClockError::Expired)
        ));
        assert!(matches!(
            Deadline::new(observation(u64::MAX - 1, u64::MAX), Duration::from_nanos(2)),
            Err(ClockError::Overflow)
        ));
        assert!(matches!(
            Deadline::new(observation(0, 0), Duration::from_secs(u64::MAX)),
            Err(ClockError::Overflow)
        ));
    }

    #[test]
    fn domain_change_or_regression_permanently_invalidates_deadline() {
        let mut deadline = Deadline::new(observation(100, 101), Duration::from_nanos(100)).unwrap();
        assert_eq!(deadline.check(observation(101, 120)), Ok(()));
        assert_eq!(
            deadline.check(observation(119, 121)),
            Err(ClockError::Regressed)
        );
        assert_eq!(
            deadline.check(observation(121, 122)),
            Err(ClockError::Unavailable)
        );

        let mut deadline = Deadline::new(observation(100, 101), Duration::from_nanos(100)).unwrap();
        let changed = sample(&fixture(domain(9), domain(9), [101, 102])).unwrap();
        assert_eq!(deadline.check(changed), Err(ClockError::DomainChanged));
        assert_eq!(
            deadline.check(observation(102, 103)),
            Err(ClockError::Unavailable)
        );
        let mut deadline = Deadline::new(observation(100, 101), Duration::from_nanos(100)).unwrap();
        let other_device = ClockDomain::new(domain(8).boot, 5, 8).unwrap();
        let changed = sample(&fixture(other_device, other_device, [101, 102])).unwrap();
        assert_eq!(deadline.check(changed), Err(ClockError::DomainChanged));
    }

    #[test]
    fn sampling_error_invalidates_deadline_without_wall_clock_fallback() {
        let mut deadline = Deadline::new(observation(100, 101), Duration::from_nanos(100)).unwrap();
        let broken = Fixture {
            domains: RefCell::new([Err(ClockError::Unavailable)].into()),
            times: RefCell::new(VecDeque::new()),
        };
        assert_eq!(
            deadline.observe_source(&broken),
            Err(ClockError::Unavailable)
        );
        assert_eq!(
            deadline.observe_source(&fixture(domain(8), domain(8), [101, 102])),
            Err(ClockError::Unavailable)
        );
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn unsupported_platform_has_no_clock() {
        assert!(matches!(sample(&SystemClock), Err(ClockError::Unavailable)));
    }
}
