//! Chooses the backups of a group that stay, with the rules of Proxmox Backup Server.

use std::collections::HashSet;

/// How many backups to keep, for the newest ones and for each kind of period.
#[derive(Clone, Copy, Debug, Default)]
pub struct Keep {
    pub last: usize,
    pub hourly: usize,
    pub daily: usize,
    pub weekly: usize,
    pub monthly: usize,
    pub yearly: usize,
}

/// Local time, because "one per day" means the day of the people who use it.
fn local(time: i64) -> time::PrimitiveDateTime {
    let mut shift = 0;
    // SAFETY: an all-zero `tm` is valid, and both pointers live during the call.
    unsafe {
        let mut parts: libc::tm = std::mem::zeroed();
        if !libc::localtime_r(&time, &mut parts).is_null() {
            shift = parts.tm_gmtoff;
        }
    }
    let at = time::OffsetDateTime::from_unix_timestamp(time + shift)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    time::PrimitiveDateTime::new(at.date(), at.time())
}

/// Says for every backup whether it stays. The newest backup must come first. Protected
/// ones always stay and do not count.
pub fn choose(backups: &[(i64, bool)], keep: Keep) -> Vec<bool> {
    let Keep { last, hourly, daily, weekly, monthly, yearly } = keep;
    if [last, hourly, daily, weekly, monthly, yearly] == [0; 6] {
        return vec![true; backups.len()];
    }
    type Period = fn(i64) -> (i64, i64);
    let rules: [(usize, Period); 6] = [
        (last, |t| (t, 0)),
        (hourly, |t| {
            let at = local(t);
            (i64::from(at.date().to_julian_day()), i64::from(at.hour()))
        }),
        (daily, |t| (i64::from(local(t).date().to_julian_day()), 0)),
        (weekly, |t| {
            let (year, week, _) = local(t).date().to_iso_week_date();
            (i64::from(year), i64::from(week))
        }),
        (monthly, |t| (i64::from(local(t).year()), i64::from(u8::from(local(t).month())))),
        (yearly, |t| (i64::from(local(t).year()), 0)),
    ];
    // Undecided until a rule wants a backup or has a newer one from the same period.
    let mut fate: Vec<Option<bool>> = vec![None; backups.len()];
    for (count, period) in rules.into_iter().filter(|(count, _)| *count > 0) {
        let covered: HashSet<_> = (backups.iter().zip(&fate))
            .filter(|((_, protected), fate)| !protected && **fate == Some(true))
            .map(|((time, _), _)| period(*time))
            .collect();
        let mut chosen = HashSet::new();
        for ((time, protected), fate) in backups.iter().zip(&mut fate) {
            let period = period(*time);
            if *protected || fate.is_some() || covered.contains(&period) {
                continue;
            }
            if chosen.contains(&period) {
                *fate = Some(false);
            } else if chosen.len() == count {
                break;
            } else {
                chosen.insert(period);
                *fate = Some(true);
            }
        }
    }
    backups
        .iter()
        .zip(fate)
        .map(|((_, protected), fate)| *protected || fate == Some(true))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400;

    fn kept(backups: &[(i64, bool)], keep: Keep) -> Vec<usize> {
        let fate = choose(backups, keep);
        (0..backups.len()).filter(|i| fate[*i]).collect()
    }

    #[test]
    fn rules_add_up_and_protected_backups_stay() {
        // Two backups a day for 40 days, the newest first.
        let noon = 1_700_000_000 / DAY * DAY + DAY / 2;
        let mut list: Vec<(i64, bool)> =
            (0..80).map(|i| (noon - i * DAY / 2 + 60, false)).collect();
        assert_eq!(kept(&list, Keep::default()).len(), 80, "no rule keeps everything");
        assert_eq!(kept(&list, Keep { last: 3, ..Default::default() }), [0, 1, 2]);
        let daily = kept(&list, Keep { daily: 5, ..Default::default() });
        assert_eq!(daily.len(), 5);
        assert!(daily.windows(2).all(|w| w[1] - w[0] == 2));
        // The days of the last backups are covered already.
        let both = kept(&list, Keep { last: 2, daily: 5, ..Default::default() });
        assert!(both.len() == 7 || both.len() == 6, "{both:?}");
        assert_eq!(kept(&list, Keep { yearly: 9, ..Default::default() }), [0]);
        list[50].1 = true;
        assert_eq!(kept(&list, Keep { last: 1, ..Default::default() }), [0, 50]);
    }
}
