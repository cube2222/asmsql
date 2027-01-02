//! Lets the last stage of a join choose between two ways while it runs: looking up every row, or making [groups](EarlyStage) of them first.
//!
//! Both ways end in the same groups, so a thread can change it after any batch. It works in turns of some batches, and measures how long each one takes. Now
//! and then, one of them tries the other way for a short turn. Everyone learns from that, and goes on with the faster one. Only measured times count, so
//! caches, long rows and expensive filters are all included.

use super::copies;
use crate::{
    Result,
    batch::{Columns, Filters},
    groups::before::{EarlyGroups, EarlyWorker},
    kernels::working_time,
    schedule::{Cancel, Stop},
    sink::{BATCH, Sink},
};
use compiler::EarlyStage;
use extension::grouped;
use std::{
    sync::{Mutex, OnceLock},
    time::Duration,
};

/// Whether to group the rows of the last table before they are looked up.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum GroupsFirst {
    Never,
    /// Whatever turns out to be faster.
    #[default]
    Adaptive,
    Always,
    /// Changes all the time, in an order that depends on this number. For tests.
    Random(u64),
}

/// How many batches a thread stays with a way before it looks at what others have measured, and how many it takes to try one.
const TURN: usize = 32;
const TRIAL: usize = 8;

/// Trials may take one part in this many of the time. For the first one, that's the time that everything will probably take, because it's worth the most. For
/// all others, it's the time so far.
const TIME_FOR_TRIALS: f64 = 20.0;

/// About how many seconds the first trial takes: its code has to be generated, and nothing is in any cache yet.
const FIRST_TRIAL: f64 = 0.004;

/// With fewer rows than this, there's never enough time for the first trial, even if each one takes 200 ns. Then it's better not to make any plan for it.
pub const ENOUGH_ROWS: usize = 400_000;

/// A trial is only about a few rows. So it has to say that groups take at most this many times as long as the usual way, or they aren't worth it.
const FASTER: f64 = 0.9;

/// If there are more groups than this for each row, they aren't worth it, whatever a trial says. They'd be nearly as many lookups, and in another order, while the
/// rows of a table often have values one after the other that are close together in memory.
const MOST_GROUPS: f64 = 0.5;

/// How many turns of a way count, so that the choice can change if the data does.
const TURNS_THAT_COUNT: usize = 4;

/// The same for how many new groups there are, in rows.
const MEMORY: usize = 4_000_000;

/// How long the last turns of a way took for each row, whichever thread had them.
#[derive(Clone, Copy, Default)]
struct Measured {
    last: [f64; TURNS_THAT_COUNT],
    turns: usize,
}

impl Measured {
    fn add(&mut self, time: f64) {
        self.last[self.turns % TURNS_THAT_COUNT] = time;
        self.turns += 1;
    }

    fn fastest(&self) -> f64 {
        self.last[..self.turns.min(TURNS_THAT_COUNT)].iter().copied().fold(f64::INFINITY, f64::min)
    }

    /// The average of them. Some include work for others, such as passing on the groups of a full table.
    fn time(&self) -> Option<f64> {
        let last = &self.last[..self.turns.min(TURNS_THAT_COUNT)];
        (!last.is_empty()).then(|| last.iter().sum::<f64>() / last.len() as f64)
    }
}

/// What all threads know.
pub struct Choice {
    options: GroupsFirst,
    /// About how many there are, and how many groups they can have at most.
    rows: f64,
    most_groups: f64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    usual: Measured,
    /// Just for adding rows to groups.
    adding: Measured,
    /// About how long the way with groups takes for each row, all in all. Then what that's calculated from: how long the lookups take for each group, and how
    /// many groups there are for each row.
    early: Option<f64>,
    after: f64,
    share: f64,
    /// Whether the last trial said that there are too many groups for a table.
    expects_partitions: bool,
    /// All turns with groups since then.
    since_trial: Taken,
    /// How long all turns took, and those that were trials.
    time: Duration,
    trials: Duration,
    is_trying: bool,
    /// The choice for now.
    is_early: bool,
    turns: u64,
    /// How many rows went each way.
    rows: [usize; 2],
}

/// Some batches that go the same way.
struct Turn {
    is_early: bool,
    is_trial: bool,
    /// Whether it's the first one of a thread. It takes longer than others, because nothing is in any cache yet.
    is_first: bool,
    batches: usize,
}

/// How a turn went.
#[derive(Default)]
struct Taken {
    batches: usize,
    rows: usize,
    time: Duration,
    /// For groups: how many went on, how long that took, how many fit into a table, and whether there were too many for that.
    groups: usize,
    after: Duration,
    /// How many groups are new. That's the same if it's a trial, but otherwise, tables keep them for a while.
    new: usize,
    capacity: usize,
    has_partitions: bool,
    /// Whether that wasn't the case yet when the turn started.
    has_new_partitions: bool,
}

impl Taken {
    fn add(&mut self, other: &Taken) {
        if self.rows > MEMORY {
            (self.rows, self.groups, self.new, self.after) = (self.rows / 2, self.groups / 2, self.new / 2, self.after / 2);
        }
        self.rows += other.rows;
        self.groups += other.groups;
        self.new += other.new;
        self.after += other.after;
    }
}

impl Choice {
    /// `rows` is about how many there are.
    pub fn new(options: GroupsFirst, rows: usize, most_groups: usize) -> Self {
        Choice { options, rows: rows as f64, most_groups: most_groups as f64, state: Mutex::default() }
    }

    fn next(&self) -> Turn {
        let mut state = self.state.lock().unwrap();
        state.turns += 1;
        let always = |is_early| Turn { is_early, is_trial: false, is_first: false, batches: TURN };
        match self.options {
            GroupsFirst::Never => return always(false),
            GroupsFirst::Always => return always(true),
            GroupsFirst::Random(seed) => {
                let number = (seed + 1).wrapping_mul(state.turns).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32;
                return Turn { is_early: number & 1 == 1, is_trial: number & 2 == 2, is_first: false, batches: 1 + (number >> 2) as usize % 5 };
            }
            GroupsFirst::Adaptive => {}
        }
        let least = if state.since_trial.rows == 0 { FASTER } else { 1.0 };
        let is_early = matches!((state.usual.time(), state.early), (Some(usual), Some(early)) if early < usual * least) && (state.is_early || state.usual.turns >= TURNS_THAT_COUNT);
        state.is_early = is_early;
        if !state.is_trying && state.can_try(is_early, self.rows) {
            state.is_trying = true;
            return Turn { is_early: !is_early, is_trial: true, is_first: false, batches: TRIAL };
        }
        // Until both are known, the choice could change at any moment.
        let is_known = state.early.is_some() && state.usual.turns >= TURNS_THAT_COUNT;
        Turn { batches: if is_known { TURN } else { TRIAL }, ..always(is_early) }
    }

    /// Something that took this long was only necessary for trying the way with groups.
    fn prepared(&self, time: Duration) {
        self.state.lock().unwrap().trials += time;
    }

    fn finished(&self, turn: &Turn, taken: &Taken) {
        let mut state = self.state.lock().unwrap();
        let (rows, all) = (taken.rows as f64, taken.time + taken.after);
        state.time += all;
        state.rows[turn.is_early as usize] += taken.rows;
        if turn.is_trial {
            state.trials += all;
            state.is_trying = false;
        }
        match turn {
            _ if taken.rows == 0 => {}
            Turn { is_early: false, is_first: true, .. } => {}
            // If it's a trial, what was measured before can be from long ago.
            Turn { is_early: false, is_trial, .. } => {
                if *is_trial {
                    state.usual = Measured::default();
                }
                state.usual.add(all.as_secs_f64() / rows);
            }
            // Without any row left after the filters, it says nothing about groups.
            Turn { is_trial: true, .. } if taken.groups == 0 => {}
            // Later, there are fewer groups for each row than after such a short time.
            Turn { is_trial: true, .. } => {
                let (groups, all_rows) = (taken.groups as f64, self.rows.max(rows));
                // If each of these few rows has a group of its own, that says nothing about the others. But there's a limit.
                let all = expected_groups(groups, rows, all_rows).min(self.most_groups);
                (state.after, state.share, state.expects_partitions) = (taken.after.as_secs_f64() / groups.max(1.0), all / all_rows, all > taken.capacity as f64);
                (state.adding, state.since_trial) = (Measured::default(), Taken::default());
                state.adding.add(taken.time.as_secs_f64() / rows);
                state.early = state.with_groups(state.expects_partitions);
                // At the start, everything takes longer, for example because tables still grow. So the trial is only compared with what comes right after it.
                state.usual = Measured::default();
            }
            // The rows aren't like those of the last trial anymore, so it doesn't count. There may be time for another one.
            Turn { .. } if taken.has_new_partitions && !state.expects_partitions => state.early = None,
            Turn { .. } => {
                state.adding.add(taken.time.as_secs_f64() / rows);
                let all = &mut state.since_trial;
                all.add(taken);
                // Each new group goes on at some time. That's better known now than after the trial, unless it's up to partitions which ones are the same.
                let (rows, new) = (all.rows as f64, all.new as f64);
                let after = (all.groups > 0).then(|| all.after.as_secs_f64() / all.groups as f64);
                if !taken.has_partitions {
                    state.share = new / rows;
                }
                state.after = after.unwrap_or(state.after);
                state.early = state.with_groups(taken.has_partitions);
            }
        }
        if state.early.is_some() && state.share > MOST_GROUPS {
            state.early = state.early.map(|early| early.max(state.usual.time().unwrap_or(0.0)));
        }
    }

    /// Says what was chosen.
    pub fn note(&self, cancel: &Cancel) {
        cancel.note(|| {
            let state = self.state.lock().unwrap();
            let time = |time: Option<f64>| time.map_or("not measured".into(), |time| format!("{:.1} ns for each", time * 1e9));
            format!("  {} rows were looked up ({}), and {} were grouped first ({})", grouped(state.rows[0]), time(state.usual.time()), grouped(state.rows[1]), time(state.early))
        });
    }
}

impl State {
    /// Whether there's enough time to try the other way than this one. `rows` is about how many there are in total.
    fn can_try(&self, is_early: bool, rows: f64) -> bool {
        let [usual, early] = [self.usual.time(), self.early];
        let (own, other) = if is_early { (early, usual) } else { (usual, early) };
        // Without any time yet, nobody knows what it takes.
        let Some(own) = own.filter(|_| self.usual.turns >= TURNS_THAT_COUNT || other.is_some()) else { return false };
        let price = other.map_or(FIRST_TRIAL, |other| other * (TRIAL * BATCH) as f64);
        let time = self.time.as_secs_f64();
        let time = match other {
            // Many turns take longer than usual at the start, so this goes by the fastest one.
            None => time.max(rows * self.usual.fastest()),
            // The slower it was, the less likely it is that it's faster by now.
            Some(other) => time * (own / other).min(1.0),
        };
        (self.trials.as_secs_f64() + price) * TIME_FOR_TRIALS <= time
    }

    /// How long everything takes for a row. With partitions, each one is written and then added to a table.
    fn with_groups(&self, has_partitions: bool) -> Option<f64> {
        Some(self.adding.time()? * if has_partitions { 2.0 } else { 1.0 } + self.after * self.share)
    }
}

/// How many different groups there are in `all` rows, if some of these have this many. That's as if all groups were about equally large. If they aren't, there
/// are more of them.
fn expected_groups(found: f64, rows: f64, all: f64) -> f64 {
    let with = |groups: f64, rows: f64| groups * (1.0 - (-rows / groups).exp());
    // More groups in total always mean more of them in these rows.
    let (mut fewest, mut most) = (found, all.max(found));
    if with(most, rows) <= found {
        return with(most, all);
    }
    for _ in 0..50 {
        let middle = (fewest * most).sqrt();
        if with(middle, rows) < found { fewest = middle } else { most = middle }
    }
    with(most, all)
}

/// What all threads need for the way with groups.
pub struct Early<'a> {
    pub groups: EarlyGroups<'a>,
    pub choice: Choice,
}

/// Something that's only made once it's needed, for all threads.
pub struct Lazy<T> {
    value: OnceLock<T>,
    is_making: Mutex<()>,
}

impl<T> Default for Lazy<T> {
    fn default() -> Self {
        Lazy { value: OnceLock::new(), is_making: Mutex::default() }
    }
}

impl<T> Lazy<T> {
    pub fn get(&self, make: impl FnOnce() -> Result<T>) -> Result<&T> {
        let _guard = if self.value.get().is_none() { Some(self.is_making.lock().unwrap()) } else { None };
        match self.value.get() {
            Some(value) => Ok(value),
            None => {
                let made = make()?;
                Ok(self.value.get_or_init(|| made))
            }
        }
    }
}

/// Makes what groups go through. It has nothing of the rest of the query yet.
pub type NewAfter<'a, S> = dyn Fn() -> Result<copies::Worker<'a, Option<S>>> + Sync + 'a;

/// A thread's end of the scan. Whichever way is taken has the rest of the query.
pub struct Worker<'a, S> {
    shared: &'a Early<'a>,
    usual: copies::Worker<'a, Option<S>>,
    /// Only once there are groups. It can take a while to make that, if functions of text in stored tables have to be calculated for it.
    after: Option<copies::Worker<'a, Option<S>>>,
    new_after: &'a NewAfter<'a, S>,
    morsel: usize,
    groups: EarlyWorker<'a>,
    turn: Turn,
    taken: Taken,
    had_partitions: bool,
    had_groups: usize,
    /// The [`working_time`] when the current morsel started, or the turn if that was later.
    start: Duration,
}

impl<'a, S: Sink> Worker<'a, S> {
    /// `usual` has the rest of the query.
    pub fn new(shared: &'a Early<'a>, filters: &'a Filters<'a>, usual: copies::Worker<'a, Option<S>>, new_after: &'a NewAfter<'a, S>) -> Result<Self> {
        let turn = Turn { is_early: false, is_trial: false, is_first: false, batches: 0 };
        Ok(Worker { shared, usual, after: None, new_after, morsel: 0, groups: EarlyWorker::new(&shared.groups, filters)?, turn, taken: Taken::default(), had_partitions: false, had_groups: 0, start: working_time() })
    }

    fn change_turn(&mut self) -> Result<()> {
        self.end_turn()?;
        let next = self.shared.choice.next();
        if next.is_early && !self.turn.is_early {
            self.give_to_after()?;
        } else if !next.is_early && let Some(after) = self.after.as_mut().filter(|_| self.turn.is_early) {
            self.usual.inner = after.inner.take();
            self.usual.inner.start_table(0);
        }
        if next.is_early && next.is_trial {
            self.groups.start_trial(next.batches * BATCH)?;
        }
        // Nothing has run yet before the first one.
        let is_first = self.turn.batches == 0;
        (self.turn, self.taken) = (Turn { is_first, ..next }, Taken::default());
        (self.had_partitions, self.had_groups) = (self.groups.has_partitions(), self.groups.groups());
        self.start = working_time();
        Ok(())
    }

    fn give_to_after(&mut self) -> Result<()> {
        let after = match &mut self.after {
            Some(after) => after,
            None => {
                let start = working_time();
                let mut after = (self.new_after)()?;
                after.start_morsel(self.morsel);
                self.shared.choice.prepared(working_time() - start);
                self.after.insert(after)
            }
        };
        after.inner = self.usual.inner.take();
        after.inner.start_table(1);
        Ok(())
    }

    fn end_turn(&mut self) -> Result<()> {
        // A trial has to show how long all of it takes. Otherwise, groups can still get more rows.
        if let Worker { groups, after: Some(after), taken, turn: Turn { is_early: true, is_trial: true, .. }, .. } = self {
            groups.pass_on(&mut |columns, rows| look_up(after, taken, columns, rows))?;
            assert!(taken.groups <= taken.rows, "all of them are from this trial");
        }
        self.taken.time = (self.taken.time + working_time() - self.start).saturating_sub(self.taken.after);
        (self.taken.capacity, self.taken.has_partitions) = (self.groups.capacity(), self.groups.has_partitions());
        self.taken.new = (self.taken.groups + self.groups.groups()).saturating_sub(self.had_groups);
        self.taken.has_new_partitions = self.taken.has_partitions && !self.had_partitions;
        if self.turn.is_early && self.turn.is_trial {
            self.groups.end_trial();
        }
        self.shared.choice.finished(&self.turn, &self.taken);
        Ok(())
    }

    /// Has to be called at the end.
    pub fn finish(&mut self) -> Result<()> {
        self.start = working_time();
        self.end_turn()
    }

    /// Whether there are groups that haven't gone on yet.
    pub fn has_groups(&self) -> bool {
        self.groups.groups() > 0 || self.groups.has_partitions()
    }

    /// The rest of the query, if no thread has groups.
    pub fn into_rest(self) -> S {
        self.usual.inner.or_else(|| self.after?.inner).expect("one of them has it")
    }

    /// Otherwise, the groups, and what takes them.
    pub fn into_groups(mut self) -> Result<(EarlyWorker<'a>, copies::Worker<'a, Option<S>>)> {
        if !self.turn.is_early {
            self.give_to_after()?;
        }
        Ok((self.groups, self.after.expect("it's there now")))
    }
}

/// Passes on the rows of some groups, and measures how long that takes.
fn look_up<S: Sink>(after: &mut copies::Worker<Option<S>>, taken: &mut Taken, columns: &mut dyn Columns, rows: usize) -> Result<()> {
    let start = working_time();
    unsafe { after.batch(columns, rows)? };
    taken.groups += rows;
    taken.after += working_time() - start;
    Ok(())
}

impl<S: Sink> Sink for Worker<'_, S> {
    fn start_morsel(&mut self, number: usize) {
        self.morsel = number;
        self.usual.start_morsel(number);
        self.after.iter_mut().for_each(|after| after.start_morsel(number));
        self.start = working_time();
    }

    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        if self.taken.batches == self.turn.batches {
            self.change_turn()?;
        }
        self.taken.batches += 1;
        self.taken.rows += rows;
        match self {
            Worker { groups, after: Some(after), taken, turn: Turn { is_early: true, .. }, .. } => unsafe { groups.add(columns, rows, &mut |columns, rows| look_up(after, taken, columns, rows)) },
            Worker { usual, .. } => unsafe { usual.batch(columns, rows) },
        }
    }

    fn end_morsel(&mut self) {
        self.taken.time += working_time() - self.start;
        self.start = working_time();
        self.usual.end_morsel();
        self.after.iter_mut().for_each(|after| after.end_morsel());
    }
}

/// What a worker has while others have the rest of the query.
impl<S: Sink> Sink for Option<S> {
    fn start_table(&mut self, number: usize) {
        self.iter_mut().for_each(|inner| inner.start_table(number));
    }

    fn start_morsel(&mut self, number: usize) {
        self.iter_mut().for_each(|inner| inner.start_morsel(number));
    }

    fn skip_rows(&mut self, rows: usize) {
        self.iter_mut().for_each(|inner| inner.skip_rows(rows));
    }

    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        unsafe { self.as_mut().expect("it's taken only while nothing runs").batch(columns, rows) }
    }

    fn ends_at_errors(&self) -> bool {
        self.as_ref().is_some_and(|inner| inner.ends_at_errors())
    }

    fn fail(&mut self, error: crate::Error) -> Result<()> {
        self.as_mut().expect("it's taken only while nothing runs").fail(error)
    }

    fn end_morsel(&mut self) {
        self.iter_mut().for_each(|inner| inner.end_morsel());
    }
}

/// Everything about the way with groups that a join has to keep while it runs.
pub fn early<'a>(stage: &'a EarlyStage, options: &'a crate::Options, memory: &'a crate::limit::QueryMemory, stop: &'a Stop, left: &'a crate::text::LeftTexts<'a>, rows: usize) -> Early<'a> {
    Early { groups: EarlyGroups::new(stage, options, memory, stop, left), choice: Choice::new(options.joins.groups_first, rows, stage.most_groups) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All rows of a trial can have a group of their own although there are few groups in total. Then it's up to how many there can be.
    #[test]
    fn a_trial_with_only_new_groups() {
        // Looking up a group takes 2 µs, and a row in the usual way 130 ns.
        let last_way = |most_groups: usize| {
            let choice = Choice::new(GroupsFirst::Adaptive, 10_000_000, most_groups);
            let turns = (0..10 * TURNS_THAT_COUNT).map(|_| {
                let turn = choice.next();
                let rows = turn.batches * BATCH;
                let nanos = |rows: usize, each: u64| Duration::from_nanos(rows as u64 * each);
                let new = if turn.is_trial { rows } else { rows / 200 };
                let taken = Taken { batches: turn.batches, rows, time: nanos(rows, if turn.is_early { 60 } else { 130 }), ..Taken::default() };
                choice.finished(&turn, &if turn.is_early { Taken { groups: new, new, after: nanos(new, 2000), capacity: usize::MAX, ..taken } } else { taken });
                (turn.is_early, turn.is_trial)
            });
            let turns: Vec<(bool, bool)> = turns.collect();
            assert!(turns.contains(&(true, true)));
            turns[turns.len() - 1].0
        };
        assert_eq!([54_000, usize::MAX].map(last_way), [true, false]);
    }

    /// If the filters leave nothing of the rows of a trial, that took hardly any time. But it doesn't mean that grouping others is as fast.
    #[test]
    fn a_trial_without_any_groups() {
        let choice = Choice::new(GroupsFirst::Adaptive, 10_000_000, usize::MAX);
        let turn = loop {
            let turn = choice.next();
            if turn.is_trial {
                break turn;
            }
            let rows = turn.batches * BATCH;
            choice.finished(&turn, &Taken { batches: turn.batches, rows, time: Duration::from_nanos(rows as u64 * 130), ..Taken::default() });
        };
        choice.finished(&turn, &Taken { batches: turn.batches, rows: turn.batches * BATCH, time: Duration::from_micros(20), capacity: usize::MAX, ..Taken::default() });
        assert_eq!(choice.state.lock().unwrap().early, None);
        assert!(choice.next().is_trial);
    }
}
