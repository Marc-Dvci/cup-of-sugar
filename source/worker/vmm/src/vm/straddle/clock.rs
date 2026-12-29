//! One time on two servers.
//!
//! A Linux machine reads the time from its processors' counters, and takes them
//! all for one. Each server's counter began when that server did, so a borrowed
//! processor's is moved by the difference. That is found by asking the other
//! server for its counter and halving how long the answer took. What is left of
//! an error is less than a message takes to go from one server to the other, and
//! nothing a processor writes gets to the other server sooner: no processor
//! can ever see that another's time was ahead of its own.
//!
//! Two servers' counters do not run at quite the same rate, and drift apart by some
//! millionths. So the difference is found again a few times a second, and the
//! borrowed processors' counters are moved by it while they are held still
//! ([`step`]): never back by more than they have been, so that none sees its own time
//! go back either.

use std::io;
use std::os::fd::AsRawFd;

use anyhow::Context;
use kvm_bindings::{Msrs, kvm_clock_data, kvm_device_attr, kvm_msr_entry};
use kvm_ioctls::{VcpuFd, VmFd};

const TSC: u32 = 0x10;
/// KVM_VCPU_TSC_CTRL's KVM_VCPU_TSC_OFFSET.
const OFFSET: u64 = 0;
/// KVM_SET_DEVICE_ATTR and KVM_GET_DEVICE_ATTR: _IOW(KVMIO, 0xe1 and 0xe2,
/// struct kvm_device_attr).
const SET_ATTRIBUTE: libc::c_ulong = 0x4018_aee1;
const GET_ATTRIBUTE: libc::c_ulong = 0x4018_aee2;

/// This server's counter now.
pub fn counter() -> u64 {
    // SAFETY: every x86-64 processor has a counter, and reading it changes nothing.
    unsafe {
        std::arch::x86_64::_mm_lfence();
        std::arch::x86_64::_rdtsc()
    }
}

/// One moment, by a server's counter and by the machine's there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moment {
    pub counter: u64,
    pub guest: u64,
}

impl Moment {
    /// What the machine's counter says when the server's says `counter`, the
    /// machine's counting `khz` a millisecond and the server's `server_khz`.
    pub fn guest_at(self, counter: u64, khz: u32, server_khz: u32) -> u64 {
        let since = i128::from(counter) - i128::from(self.counter);
        let guest = since * i128::from(khz) / i128::from(server_khz.max(1));
        self.guest.wrapping_add_signed(guest as i64)
    }
}

/// The moment the machine's counter was read on `vcpu`, which does not run: the
/// quickest of a few reads.
pub fn moment(vcpu: &VcpuFd) -> anyhow::Result<Moment> {
    let mut best: Option<(u64, Moment)> = None;
    for _ in 0..16 {
        let mut msrs = Msrs::from_entries(&[kvm_msr_entry {
            index: TSC,
            ..Default::default()
        }])
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let before = counter();
        vcpu.get_msrs(&mut msrs)
            .context("cannot read a processor's counter")?;
        let took = counter() - before;
        let read = Moment {
            counter: before + took / 2,
            guest: msrs.as_slice()[0].data,
        };
        if best.is_none_or(|(quickest, _)| took < quickest) {
            best = Some((took, read));
        }
    }
    best.map(|(_, moment)| moment)
        .context("a processor's counter was never read")
}

fn attribute(vcpu: &VcpuFd, request: libc::c_ulong, value: &mut u64) -> io::Result<()> {
    let attribute = kvm_device_attr {
        flags: 0,
        group: 0,
        attr: OFFSET,
        addr: std::ptr::from_mut(value).addr() as u64,
    };
    // SAFETY: the descriptor is a processor's, and the attribute's value a u64 that lives through the call.
    match unsafe { libc::ioctl(vcpu.as_raw_fd(), request, &raw const attribute) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// How far the machine's counter on `vcpu` is from the server's.
pub fn offset(vcpu: &VcpuFd) -> anyhow::Result<u64> {
    let mut value = 0;
    attribute(vcpu, GET_ATTRIBUTE, &mut value).context("cannot read a processor's counter")?;
    Ok(value)
}

pub fn set_offset(vcpu: &VcpuFd, offset: u64) -> anyhow::Result<()> {
    let mut value = offset;
    attribute(vcpu, SET_ATTRIBUTE, &mut value).context("cannot set a processor's counter")
}

/// The offset that has the machine's counter on `vcpu` say `wanted`'s at its
/// moment, whatever the processor's rate.
pub fn offset_for(vcpu: &VcpuFd, wanted: Moment, khz: u32, server_khz: u32) -> anyhow::Result<u64> {
    let now = moment(vcpu)?;
    let should = wanted.guest_at(now.counter, khz, server_khz);
    Ok(offset(vcpu)?.wrapping_add(should.wrapping_sub(now.guest)))
}

/// How far a borrowed processor's counter is moved at once, of the `wanted` ticks it is
/// wrong by: back by no more than `held` ticks, for which it has been still.
pub fn step(wanted: i64, held: u64) -> i64 {
    wanted.max(-i64::try_from(held).unwrap_or(i64::MAX))
}

/// Which of the answers to a few pings came back the quickest: home's counter
/// half-way, and the other server's then.
#[derive(Debug, Default)]
pub struct Quickest {
    best: Option<(u64, u64, u64)>,
}

impl Quickest {
    pub fn heard(&mut self, sent: u64, read: u64, now: u64) {
        let took = now.wrapping_sub(sent);
        if self.best.is_none_or(|(quickest, ..)| took < quickest) {
            self.best = Some((took, sent + took / 2, read));
        }
    }

    /// Home's counter and the other's at one moment, and how long the question
    /// and its answer took together.
    pub fn found(&self) -> Option<(u64, u64, u64)> {
        self.best.map(|(took, home, other)| (home, other, took))
    }
}

/// The machine's clock (kvm-clock) as KVM keeps it here, in nanoseconds, and the
/// server's counter then.
pub fn clock(vm: &VmFd) -> anyhow::Result<(u64, u64)> {
    let before = counter();
    let data = vm.get_clock().context("cannot read the machine's clock")?;
    let after = counter();
    let host = match data.flags & kvm_bindings::KVM_CLOCK_HOST_TSC {
        0 => before + (after - before) / 2,
        _ => data.host_tsc,
    };
    Ok((data.clock, host))
}

/// Has the machine's clock here say `clock` nanoseconds when the server's counter
/// says `at`, as nearly as it can be set.
pub fn set_clock(vm: &VmFd, clock_then: u64, at: u64, server_khz: u32) -> anyhow::Result<()> {
    let should_at = |counter: u64| {
        let since = i128::from(counter) - i128::from(at);
        let nanos = since * 1_000_000 / i128::from(server_khz.max(1));
        clock_then.wrapping_add_signed(nanos as i64)
    };
    let mut late = 0i64;
    for _ in 0..4 {
        let set = kvm_clock_data {
            clock: should_at(counter()).wrapping_add_signed(late),
            ..Default::default()
        };
        vm.set_clock(&set)
            .context("cannot set the machine's clock")?;
        let (is, when) = clock(vm)?;
        let wrong = should_at(when).wrapping_sub(is).cast_signed();
        if wrong.abs() < 500 {
            break;
        }
        late += wrong;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_machines_counter_goes_on_at_its_own_rate_before_and_after_a_moment() {
        let moment = Moment {
            counter: 1_000_000,
            guest: 50,
        };
        assert_eq!(moment.guest_at(1_000_000, 2_000, 4_000), 50);
        assert_eq!(moment.guest_at(1_004_000, 2_000, 4_000), 2_050);
        assert_eq!(moment.guest_at(999_960, 4_000, 4_000), 10);
    }

    #[test]
    fn a_counter_goes_forward_at_once_and_back_only_by_the_time_it_was_still() {
        assert_eq!(step(90_000, 10), 90_000);
        assert_eq!(step(-400, 5_000), -400);
        assert_eq!(step(-9_000, 5_000), -5_000);
        assert_eq!(step(-9_000, 0), 0);
    }

    #[test]
    fn the_answer_that_came_back_quickest_is_the_one_kept() {
        let mut quickest = Quickest::default();
        assert_eq!(quickest.found(), None);
        quickest.heard(1_000, 70_000, 1_900);
        quickest.heard(2_000, 70_950, 2_100);
        quickest.heard(3_000, 72_300, 3_700);
        assert_eq!(quickest.found(), Some((2_050, 70_950, 100)));
    }
}
