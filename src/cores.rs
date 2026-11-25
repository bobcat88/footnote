//! CPU affinity and thread count for the docs embedding worker (#628, #632):
//! - **High:** every physical core but one, with one Performance core (highest efficiency class) left free.
//! - **Medium:** half the physical cores (default: busy, not hammered).
//! - **Low:** 1 thread below 12 physical cores (including 8–11 cores), 2 threads from 12 physical cores.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Effort {
    Low,
    Medium,
    High,
}

impl Effort {
    pub(crate) fn parse(s: &str) -> Self {
        match s {
            "low" => Self::Low,
            "high" => Self::High,
            _ => Self::Medium,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// Apply `effort` to this process's affinity mask and bulk-embedding thread count; returns the thread count chosen.
pub(crate) fn apply(effort: Effort) -> Option<usize> {
    if let Some((mask, threads)) = cores().and_then(|c| plan(&c, effort)) {
        let _ = set_affinity(mask);
        footnote_search::encoder::BULK_THREADS
            .store(threads.max(1), std::sync::atomic::Ordering::Relaxed);
        return Some(threads);
    }
    let n = std::thread::available_parallelism().ok()?.get();
    let threads = threads_for(n, effort);
    footnote_search::encoder::BULK_THREADS
        .store(threads.max(1), std::sync::atomic::Ordering::Relaxed);
    Some(threads)
}

fn threads_for(total_cores: usize, effort: Effort) -> usize {
    match effort {
        Effort::High => total_cores.saturating_sub(1).max(1),
        Effort::Medium => (total_cores / 2).max(1),
        Effort::Low => {
            if total_cores >= 12 {
                2
            } else {
                1
            }
        }
    }
}

/// From `(efficiency class, logical-processor mask)` per physical core: the affinity mask for `effort` (always sparing
/// the first core of the highest efficiency class when more than one core exists) and the thread count.
fn plan(cores: &[(u8, usize)], effort: Effort) -> Option<(usize, usize)> {
    if cores.is_empty() {
        return None;
    }
    if cores.len() == 1 {
        return Some((cores[0].1, 1));
    }
    let top = cores.iter().map(|c| c.0).max()?;
    let spared_idx = cores.iter().position(|c| c.0 == top)?;
    let threads = threads_for(cores.len(), effort);
    let mask = match effort {
        Effort::High => {
            let all = cores.iter().fold(0, |m, c| m | c.1);
            all & !cores[spared_idx].1
        }
        Effort::Medium | Effort::Low => cores
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != spared_idx)
            .take(threads)
            .fold(0, |m, (_, c)| m | c.1),
    };
    Some((mask, threads))
}

/// From `(efficiency class, logical-processor mask)` per physical core: the mask without the first core of the highest
/// class, and the number of cores left (#628).
#[cfg(test)]
fn keep_mask(cores: &[(u8, usize)]) -> Option<(usize, usize)> {
    (cores.len() > 1)
        .then(|| plan(cores, Effort::High))
        .flatten()
}

#[cfg(windows)]
fn cores() -> Option<Vec<(u8, usize)>> {
    use windows_sys::Win32::System::SystemInformation::{
        GetLogicalProcessorInformationEx, RelationProcessorCore,
        SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
    };
    let mut len = 0u32;
    // SAFETY: a null buffer with length 0 only asks for the size needed.
    unsafe {
        GetLogicalProcessorInformationEx(RelationProcessorCore, std::ptr::null_mut(), &mut len)
    };
    let mut buf = vec![0u64; (len as usize).div_ceil(8)]; // u64: the records need 8-byte alignment
    // SAFETY: `buf` holds at least `len` bytes, the size the first call asked for.
    let ok = unsafe {
        GetLogicalProcessorInformationEx(RelationProcessorCore, buf.as_mut_ptr().cast(), &mut len)
    };
    if ok == 0 {
        return None;
    }
    let (mut out, mut at) = (Vec::new(), 0usize);
    while at < len as usize {
        // SAFETY: Windows wrote `len` bytes of back-to-back records, each `Size` bytes long, starting at an aligned buffer.
        let info = unsafe {
            &*(buf.as_ptr().cast::<u8>().add(at) as *const SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX)
        };
        // SAFETY: RelationProcessorCore records carry the Processor variant.
        let core = unsafe { &info.Anonymous.Processor };
        let group = core.GroupMask[0];
        if group.Group != 0 {
            return None; // shortcut: more than 64 logical processors span groups; one affinity mask cannot cover them
        }
        out.push((core.EfficiencyClass, group.Mask));
        at += info.Size as usize;
    }
    Some(out)
}

#[cfg(windows)]
fn set_affinity(mask: usize) -> bool {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessAffinityMask};
    // SAFETY: the pseudo-handle of this process and a mask of processors that exist.
    unsafe { SetProcessAffinityMask(GetCurrentProcess(), mask) != 0 }
}

// shortcut: Windows only (the supported platform); elsewhere the worker keeps the thread count formula without pinning.
#[cfg(not(windows))]
fn cores() -> Option<Vec<(u8, usize)>> {
    None
}

#[cfg(not(windows))]
fn set_affinity(_: usize) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::{Effort, keep_mask, plan};

    #[test]
    fn spares_the_first_performance_core() {
        // 12-core AMD with SMT: one class, cores own processor pairs; core 0 (processors 0 and 1) is spared.
        let amd: Vec<(u8, usize)> = (0..12).map(|i| (0, 0b11 << (2 * i))).collect();
        assert_eq!(keep_mask(&amd), Some(((1 << 24) - 1 - 0b11, 11)));
        // Hybrid Intel listed E-cores first: the first P-core (class 1, processors 4 and 5) is spared.
        let hybrid = [
            (0, 1),
            (0, 2),
            (0, 4),
            (0, 8),
            (1, 0b11 << 4),
            (1, 0b11 << 6),
        ];
        assert_eq!(keep_mask(&hybrid), Some((0b1100_1111, 5)));
        assert_eq!(keep_mask(&[(0, 1)]), None, "one core: nothing to spare");
        assert_eq!(keep_mask(&[]), None);
    }

    #[test]
    fn effort_levels_set_threads_and_affinity_for_4_8_12_and_24_cores() {
        let cpu = |n: usize| -> Vec<(u8, usize)> { (0..n).map(|i| (0, 1usize << i)).collect() };
        for (n, low, med, high) in [(4, 1, 2, 3), (8, 1, 4, 7), (12, 2, 6, 11), (24, 2, 12, 23)] {
            let c = cpu(n);
            let (low_mask, low_t) = plan(&c, Effort::Low).unwrap();
            let (med_mask, med_t) = plan(&c, Effort::Medium).unwrap();
            let (high_mask, high_t) = plan(&c, Effort::High).unwrap();
            assert_eq!((low_t, med_t, high_t), (low, med, high), "{n} cores");
            // Core 0 (mask bit 1) is always spared, and each mask selects as many physical cores as threads.
            assert_eq!(low_mask & 1, 0, "{n} cores low spares core 0");
            assert_eq!(med_mask & 1, 0, "{n} cores medium spares core 0");
            assert_eq!(high_mask & 1, 0, "{n} cores high spares core 0");
            assert_eq!(low_mask.count_ones() as usize, low);
            assert_eq!(med_mask.count_ones() as usize, med);
            assert_eq!(high_mask.count_ones() as usize, high);
        }
    }
}
