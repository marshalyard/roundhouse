//! Which call goes to which instance, and how many instances there should be.
//!
//! Everything is decided here, one thing after the other, by whoever holds the lock around it. So an
//! instance is never let go while a call is being given to it. Nothing here waits or starts anything.

use std::collections::VecDeque;

use tokio::time::Instant;

/// The instances `I` of one function, and the calls `W` that wait for one.
pub struct Pool<I, W> {
    limits: Limits,
    members: Vec<Member<I>>,
    /// Instances that were asked for and take no calls yet.
    starting: u32,
    waiting: VecDeque<(u64, W)>,
    /// Numbers for members and for calls that wait.
    next: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Calls at once in one instance.
    pub per_instance: u32,
    pub instances: u32,
    pub waiting: u32,
    /// Instances that are kept without calls.
    pub warm: u32,
}

struct Member<I> {
    number: u64,
    instance: I,
    calls: u32,
    /// When its last call ended.
    since: Instant,
}

/// What becomes of a call that comes.
pub enum Entered<I> {
    /// It has a place on this member.
    Here(u64, I),
    /// It has this number, and is given a place later.
    Waits(u64),
    /// Too many wait.
    Full,
}

/// A call that waited, and the member on which it has a place now.
pub type Given<I, W> = (W, u64, I);

impl<I: Clone, W> Pool<I, W> {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            members: Vec::new(),
            starting: 0,
            waiting: VecDeque::new(),
            next: 0,
        }
    }

    fn number(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// Gives a call a place, or lets it wait with `waiter`. It goes to the busiest member with a free
    /// place, so that the others become idle.
    pub fn enter(&mut self, waiter: W) -> Entered<I> {
        // Whoever waits is first. There is no free place then, but this does not rely on it.
        if self.waiting.is_empty() {
            let most = self.limits.per_instance;
            let free = self.members.iter_mut().filter(|one| one.calls < most);
            if let Some(member) = free.max_by_key(|one| one.calls) {
                member.calls += 1;
                return Entered::Here(member.number, member.instance.clone());
            }
        }
        if self.waiting.len() >= self.limits.waiting as usize {
            return Entered::Full;
        }
        let number = self.number();
        self.waiting.push_back((number, waiter));
        Entered::Waits(number)
    }

    /// Whether a call waits.
    pub fn waits(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// How many instances to start now, also those to keep `warm` if that is asked. They count as starting from here on, until [`Pool::ready`] or
    /// [`Pool::failed`] is called for each.
    pub fn missing(&mut self, warm: bool) -> u32 {
        let calls: u32 = self.members.iter().map(|one| one.calls).sum();
        let calls = calls as usize + self.waiting.len();
        let wanted = calls.div_ceil(self.limits.per_instance as usize);
        let least = if warm { self.limits.warm as usize } else { 0 };
        let wanted = wanted.max(least).min(self.limits.instances as usize);
        let missing = wanted.saturating_sub(self.members.len() + self.starting as usize);
        let missing = u32::try_from(missing).unwrap_or(u32::MAX);
        self.starting += missing;
        missing
    }

    /// Takes an instance that has started, and gives its places to those who wait.
    pub fn ready(&mut self, instance: I, now: Instant) -> Vec<Given<I, W>> {
        self.starting = self.starting.saturating_sub(1);
        let number = self.number();
        self.members.push(Member {
            number,
            instance,
            calls: 0,
            since: now,
        });
        self.give()
    }

    /// Notes that one is not started after all, and another may be.
    pub fn cancelled(&mut self) {
        self.starting = self.starting.saturating_sub(1);
    }

    /// Notes that one did not start. If no other can take them, this gives those who wait.
    pub fn failed(&mut self) -> Vec<W> {
        self.starting = self.starting.saturating_sub(1);
        self.hopeless()
    }

    /// Those who wait, if there is nothing that they could wait for.
    pub fn hopeless(&mut self) -> Vec<W> {
        if self.starting > 0 || !self.members.is_empty() {
            return Vec::new();
        }
        self.waiting.drain(..).map(|(_, waiter)| waiter).collect()
    }

    fn give(&mut self) -> Vec<Given<I, W>> {
        let mut given = Vec::new();
        for member in &mut self.members {
            while member.calls < self.limits.per_instance {
                let Some((_, waiter)) = self.waiting.pop_front() else {
                    return given;
                };
                member.calls += 1;
                given.push((waiter, member.number, member.instance.clone()));
            }
        }
        given
    }

    /// Frees the place of a call that has ended.
    pub fn left(&mut self, number: u64, now: Instant) -> Vec<Given<I, W>> {
        if let Some(member) = self.members.iter_mut().find(|one| one.number == number) {
            member.calls = member.calls.saturating_sub(1);
            member.since = now;
        }
        self.give()
    }

    /// Forgets a call that no longer waits.
    pub fn forget(&mut self, number: u64) {
        self.waiting.retain(|(waiting, _)| *waiting != number);
    }

    /// Lets a member go, whose calls are finished without counting here. Another may be missing then.
    pub fn retire(&mut self, which: impl Fn(&I) -> bool) -> Vec<I> {
        let gone = self.members.extract_if(.., |one| which(&one.instance));
        gone.map(|one| one.instance).collect()
    }

    /// Lets those go that have had no call since `then`, but for the last ones if some are to be kept
    /// `warm`.
    pub fn idle(&mut self, then: Instant, warm: bool) -> Vec<I> {
        let least = if warm { self.limits.warm as usize } else { 0 };
        let mut spare = self.members.len().saturating_sub(least);
        let idle = |one: &mut Member<I>| {
            let goes = one.calls == 0 && one.since <= then && spare > 0;
            spare -= usize::from(goes);
            goes
        };
        let gone = self.members.extract_if(.., idle);
        gone.map(|one| one.instance).collect()
    }

    /// Those that take calls.
    pub fn all(&self) -> impl Iterator<Item = &I> {
        self.members.iter().map(|one| &one.instance)
    }

    /// Since when the one has been idle that has been for the longest, and before it whether it is one
    /// to keep warm.
    pub fn idle_since(&self) -> Option<(bool, Instant)> {
        let is_warm = self.members.len() <= self.limits.warm as usize;
        let idle = self.members.iter().filter(|one| one.calls == 0);
        idle.map(|one| (is_warm, one.since)).min()
    }

    /// How many instances there are that are starting, have calls and have none, and how many calls wait.
    pub fn counts(&self) -> [u32; 4] {
        let busy = self.members.iter().filter(|one| one.calls > 0).count();
        let idle = self.members.len() - busy;
        let count = |count| u32::try_from(count).unwrap_or(u32::MAX);
        let waiting = count(self.waiting.len());
        [self.starting, count(busy), count(idle), waiting]
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::time::Duration;

    use super::*;

    const LIMITS: Limits = Limits {
        per_instance: 2,
        instances: 3,
        waiting: 4,
        warm: 0,
    };

    fn here(entered: &Entered<u32>) -> Option<u32> {
        match entered {
            Entered::Here(_, instance) => Some(*instance),
            _ => None,
        }
    }

    #[test]
    fn no_more_are_started_than_the_calls_need() {
        let mut pool = Pool::<u32, u32>::new(LIMITS);
        assert_eq!(pool.missing(false), 0);
        for (call, missing) in [(1, 1), (2, 0), (3, 1), (4, 0)] {
            assert!(matches!(pool.enter(call), Entered::Waits(_)));
            assert_eq!(pool.missing(false), missing, "{call}");
        }
        assert!(matches!(pool.enter(5), Entered::Full));
        let given = pool.ready(7, Instant::now());
        assert_eq!(given.iter().map(|one| one.0).collect::<Vec<_>>(), [1, 2]);
        // The other still comes, and nobody is given up.
        assert!(pool.failed().is_empty());
        assert_eq!(pool.missing(false), 1);
    }

    #[test]
    fn the_busiest_is_used_and_the_others_become_idle() {
        let now = Instant::now();
        let mut pool = Pool::<u32, ()>::new(LIMITS);
        pool.ready(1, now);
        pool.ready(2, now);
        let first = here(&pool.enter(())).unwrap();
        assert_eq!(here(&pool.enter(())), Some(first));
        assert_ne!(here(&pool.enter(())), Some(first));
        let later = now + Duration::from_secs(9);
        assert!(
            pool.idle(later, true).is_empty(),
            "one with calls was let go"
        );
    }

    /// Small and always the same, so that a failure can be repeated.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, sides: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            usize::try_from(self.0 % sides as u64).unwrap()
        }
    }

    #[test]
    fn in_any_order_no_call_is_lost_and_no_limit_broken() {
        let began = Instant::now();
        for seed in 1..=2000 {
            let mut dice = Dice(0x9E37_79B9_7F4A_7C15_u64.wrapping_mul(seed));
            let instances = 1 + u32::try_from(dice.roll(4)).unwrap();
            let limits = Limits {
                per_instance: 1 + u32::try_from(dice.roll(3)).unwrap(),
                instances,
                waiting: 1 + u32::try_from(dice.roll(5)).unwrap(),
                warm: u32::try_from(dice.roll(3)).unwrap().min(instances),
            };
            let mut pool = Pool::<u32, u32>::new(limits);
            let (mut now, mut next, mut starting) = (began, 0, 0);
            let mut there = BTreeSet::new();
            let mut waiting = BTreeMap::new();
            // The member and the instance of each.
            let mut running: Vec<(u64, u32)> = Vec::new();
            for step in 0..300 {
                now += Duration::from_millis(10);
                next += 1;
                let mut given = Vec::new();
                match dice.roll(9) {
                    0..=2 => match pool.enter(next) {
                        Entered::Here(member, instance) => running.push((member, instance)),
                        Entered::Waits(number) => {
                            waiting.insert(next, number);
                        }
                        Entered::Full => assert_eq!(waiting.len(), limits.waiting as usize),
                    },
                    3 if !running.is_empty() => {
                        let (member, _) = running.swap_remove(dice.roll(running.len()));
                        given = pool.left(member, now);
                    }
                    4 if starting > 0 => {
                        starting -= 1;
                        there.insert(next);
                        given = pool.ready(next, now);
                    }
                    5 if starting > 0 => {
                        starting -= 1;
                        for call in pool.failed() {
                            assert!(there.is_empty() && starting == 0);
                            waiting.remove(&call).expect("one that waits");
                        }
                    }
                    6 => {
                        let warm = dice.roll(2) == 0;
                        let gone = pool.idle(now - Duration::from_millis(50), warm);
                        let any = !gone.is_empty();
                        for gone in gone {
                            assert!(there.remove(&gone));
                            assert!(running.iter().all(|one| one.1 != gone), "it has calls");
                        }
                        let kept = there.len() >= limits.warm as usize;
                        assert!(kept || !warm || !any, "a warm one was let go");
                        if let Some(call) = waiting.keys().next().copied() {
                            pool.forget(waiting.remove(&call).unwrap());
                        }
                    }
                    7 if !there.is_empty() => {
                        let one = *there.iter().nth(dice.roll(there.len())).unwrap();
                        assert_eq!(pool.retire(|instance| *instance == one), [one]);
                        there.remove(&one);
                    }
                    8 if starting > 0 => {
                        starting -= 1;
                        pool.cancelled();
                    }
                    _ => {}
                }
                for (call, member, instance) in given {
                    assert_eq!(waiting.keys().next(), Some(&call), "not in order");
                    waiting.remove(&call);
                    running.push((member, instance));
                }
                let warm = dice.roll(2) == 0;
                starting += pool.missing(warm);
                let at = format!("seed {seed}, step {step}");
                let all = there.len() + starting as usize;
                assert!(all <= limits.instances as usize, "{at}");
                assert!(!warm || all >= limits.warm as usize, "{at}");
                for instance in &there {
                    let calls = running.iter().filter(|one| one.1 == *instance).count();
                    assert!(calls <= limits.per_instance as usize, "{at}");
                    let free = calls < limits.per_instance as usize;
                    assert!(!free || waiting.is_empty(), "{at}: a place is free");
                }
                let hope = waiting.is_empty() || all > 0;
                assert!(hope, "{at}: a call waits for nothing");
            }
        }
    }
}
