//! `timelab constraint-sweep` — which parameter does the Mach
//! time-constraint floor actually bind on?
//!
//! TR-01 found `thread_policy_set(THREAD_TIME_CONSTRAINT_POLICY)` rejected
//! below a 100 µs period and granted at exactly 100 µs, but it sized every
//! reservation with one rule (`computation = period/2`,
//! `constraint = period`), so `period` and `computation` moved together and
//! neither could be blamed. ADR 0008's burst floor rests on that boundary:
//! if the limit is on `computation`, an honest small-budget reservation at
//! a shorter period might be grantable, and sub-100 µs bursts open up.
//!
//! This subcommand separates the parameters. Four phases:
//!
//! 1. **grid** — `period` × `computation` × `constraint` × `preemptible`,
//!    every cell a real `thread_policy_set` whose exact return code and
//!    read-back are recorded.
//! 2. **bisections** — one axis at a time, everything else held fixed, down
//!    to the resolution of a single mach tick.
//! 3. **pacing** — for reservations the kernel *grants* with a small
//!    computation budget, what the scheduler actually delivers to a
//!    spin-hybrid that honors that budget. TR-01 sampled a thread respecting
//!    a large budget and a thread blowing through one; this is the middle.
//! 4. **verdict** — the smallest period, computation and constraint granted
//!    anywhere in the run, and the smallest period whose pacing held.
//!
//! Every attempt runs on its own short-lived thread: a time-constraint
//! reservation cannot be reliably undone, so a reused thread would carry
//! one cell's scheduling treatment into the next.
//!
//! macOS APIs consulted: `thread_policy_set(2)` / `thread_policy_get(2)`
//! with `THREAD_TIME_CONSTRAINT_POLICY` (`<mach/thread_policy.h>`), via
//! [`crate::sys::priority`]. The pacing phase uses [`crate::pacing`], the
//! same loop `timelab sleep` reports, so the two commands' numbers are
//! directly comparable.

use std::collections::BTreeMap;
use std::thread;

use crate::json::Json;
use crate::pacing::{self, Method, Outcome};
use crate::stats::fmt_ns;
use crate::sys::clock::MachTimebase;
use crate::sys::priority::{self, ConstraintAttempt, TimeConstraint};

/// The period floor TR-01 measured with its single sizing rule. Every
/// "did the floor move?" question in this module is asked against it.
pub const TR01_PERIOD_FLOOR_NS: u64 = 100_000;

/// How many extra sub-floor reservations the pacing phase will measure if
/// the grid finds any. A cap, not a target: it exists so a surprising
/// kernel cannot turn phase 3 into an unbounded run.
const MAX_SUB_FLOOR_PACED: usize = 4;

/// Above this fraction of a paced run's periods spoiled (more than half),
/// there are not enough honest samples left to trust a budget-use
/// aggregate — the mean or median of the survivors would describe how
/// contended the machine was, not how the thread paces. Past this line
/// [`pace_one`] reports no measurement at all rather than a number that
/// looks precise and is not; R-14's own trigger case (0.125 read back
/// against a nominal 0.5, later traced to roughly three-quarters of
/// periods spoiled) sat well past it.
const MAX_SPOILED_FRACTION: f64 = 0.5;

/// What to put in `constraint` for a grid cell.
///
/// `constraint` is the deadline by which the declared computation must be
/// finished, counted from the start of the period. TR-01 only ever set it
/// equal to `period`, so these are the "constraint ≠ period" variants the
/// brief asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstraintMode {
    /// `constraint = computation` — the tightest deadline that can possibly
    /// be met, and the smallest legal value if the kernel enforces
    /// `constraint >= computation`.
    EqComputation,
    /// `constraint = period / 2`.
    HalfPeriod,
    /// `constraint = period` — TR-01's rule.
    EqPeriod,
    /// `constraint = 2 × period` — a deadline deliberately looser than the
    /// period, i.e. "finish this eventually".
    TwicePeriod,
}

impl ConstraintMode {
    pub fn name(self) -> &'static str {
        match self {
            ConstraintMode::EqComputation => "computation",
            ConstraintMode::HalfPeriod => "period/2",
            ConstraintMode::EqPeriod => "period",
            ConstraintMode::TwicePeriod => "2*period",
        }
    }

    /// The `constraint` value this mode produces, in nanoseconds.
    pub fn value_ns(self, period_ns: u64, computation_ns: u64) -> u64 {
        match self {
            ConstraintMode::EqComputation => computation_ns.max(1),
            ConstraintMode::HalfPeriod => (period_ns / 2).max(1),
            ConstraintMode::EqPeriod => period_ns.max(1),
            ConstraintMode::TwicePeriod => period_ns.saturating_mul(2).max(1),
        }
    }
}

/// Knobs for one `constraint-sweep` run.
#[derive(Debug, Clone)]
pub struct Config {
    pub periods_ns: Vec<u64>,
    pub computations_ns: Vec<u64>,
    pub constraint_modes: Vec<ConstraintMode>,
    pub preemptible: Vec<bool>,
    /// Periods the pacing phase measures, on top of anything sub-floor the
    /// grid turns up.
    pub pace_periods_ns: Vec<u64>,
    /// Computation budgets the pacing phase declares at each period. A
    /// combination whose budget exceeds its period is skipped here — that
    /// case only earns measurement where the kernel's own floor forces it,
    /// which the sub-floor list picks up separately.
    pub pace_computations_ns: Vec<u64>,
    /// Fractions of the declared budget the paced thread actually spends.
    /// Below 1.0 is an honest thread; above 1.0 is the overrun TR-01
    /// measured being punished, kept as the contrast row.
    pub budget_use: Vec<f64>,
    /// Add a pure-spin row to every granted reservation: a thread that
    /// consumes its entire period and never sleeps. This is TR-01's
    /// punished case, measured here so the difference between "over budget"
    /// and "never yields" is one table rather than two tools.
    pub spin_control: bool,
    pub samples: usize,
    pub warmup: usize,
    pub max_run_secs: f64,
    /// Bisection stops when the bracket is this narrow. 0 means one mach
    /// tick, below which two nanosecond values are the same request.
    pub bisect_tolerance_ns: u64,
    pub run_pacing: bool,
}

impl Config {
    /// The bisection tolerance actually used, resolving 0 to one tick.
    pub fn tolerance_ns(&self) -> u64 {
        if self.bisect_tolerance_ns == 0 {
            MachTimebase::get().tick_ns().ceil() as u64
        } else {
            self.bisect_tolerance_ns
        }
        .max(1)
    }

    pub fn to_json(&self) -> Json {
        Json::obj([
            ("periods_ns", int_array(&self.periods_ns)),
            ("computations_ns", int_array(&self.computations_ns)),
            (
                "constraint_modes",
                Json::Arr(
                    self.constraint_modes
                        .iter()
                        .map(|m| Json::str(m.name()))
                        .collect(),
                ),
            ),
            (
                "preemptible",
                Json::Arr(self.preemptible.iter().map(|p| Json::Bool(*p)).collect()),
            ),
            ("pace_periods_ns", int_array(&self.pace_periods_ns)),
            (
                "pace_computations_ns",
                int_array(&self.pace_computations_ns),
            ),
            (
                "budget_use",
                Json::Arr(self.budget_use.iter().map(|v| Json::num(*v)).collect()),
            ),
            ("samples", Json::Int(self.samples as i64)),
            ("warmup", Json::Int(self.warmup as i64)),
            ("max_run_secs", Json::num(self.max_run_secs)),
            ("bisect_tolerance_ns", Json::Int(self.tolerance_ns() as i64)),
            ("run_pacing", Json::Bool(self.run_pacing)),
            ("spin_control", Json::Bool(self.spin_control)),
        ])
    }
}

/// One cell of the grant map.
#[derive(Debug, Clone)]
pub struct GridCell {
    pub mode: ConstraintMode,
    pub attempt: ConstraintAttempt,
}

impl GridCell {
    fn to_json(&self) -> Json {
        Json::obj([
            ("constraint_mode", Json::str(self.mode.name())),
            ("attempt", self.attempt.to_json()),
        ])
    }
}

/// Where a boundary was found: the two adjacent requests that straddle it.
#[derive(Debug, Clone, Copy)]
pub struct Boundary {
    pub reject_ns: u64,
    pub grant_ns: u64,
    /// True when the larger value is the granted one (a floor); false when
    /// the smaller value is (a ceiling).
    pub granted_above: bool,
}

/// One axis, bisected with everything else held fixed.
#[derive(Debug, Clone)]
pub struct Bisection {
    /// The parameter being varied.
    pub axis: &'static str,
    /// What was held fixed while it varied — the whole point of the sweep.
    pub held: &'static str,
    pub lo_ns: u64,
    pub hi_ns: u64,
    pub lo_granted: bool,
    pub hi_granted: bool,
    /// `None` when both ends of the range agree, i.e. no boundary lies
    /// inside it. That is a result, not a failure.
    pub boundary: Option<Boundary>,
    pub tolerance_ns: u64,
    /// Every `thread_policy_set` this bisection performed, in order.
    pub probes: Vec<ConstraintAttempt>,
}

impl Bisection {
    fn to_json(&self) -> Json {
        Json::obj([
            ("axis", Json::str(self.axis)),
            ("held", Json::str(self.held)),
            ("lo_ns", Json::Int(self.lo_ns as i64)),
            ("hi_ns", Json::Int(self.hi_ns as i64)),
            ("lo_granted", Json::Bool(self.lo_granted)),
            ("hi_granted", Json::Bool(self.hi_granted)),
            ("tolerance_ns", Json::Int(self.tolerance_ns as i64)),
            (
                "boundary",
                match self.boundary {
                    Some(b) => Json::obj([
                        ("reject_ns", Json::Int(b.reject_ns as i64)),
                        ("grant_ns", Json::Int(b.grant_ns as i64)),
                        ("granted_above", Json::Bool(b.granted_above)),
                    ]),
                    None => Json::Null,
                },
            ),
            ("probe_count", Json::Int(self.probes.len() as i64)),
            (
                "probes",
                Json::Arr(self.probes.iter().map(ConstraintAttempt::to_json).collect()),
            ),
        ])
    }
}

/// One paced run under a granted reservation.
#[derive(Debug, Clone)]
pub struct PaceRun {
    /// Fraction of the computation budget in force that this thread set out
    /// to spend.
    pub budget_use: f64,
    pub spin_margin_ns: u64,
    /// True when the margin covers the whole period, i.e. the thread never
    /// sleeps. TR-01's punished row, reproduced here as a control.
    pub pure_spin: bool,
    /// The computation budget actually in force — the kernel's, not the
    /// request's, since it may have raised it.
    pub effective_computation_ns: u64,
    pub outcome: Outcome,
    /// CPU consumed per *honest* elapsed period — spoiled periods (see
    /// [`Outcome::spoiled_periods`]) are excluded rather than averaged in
    /// as zeros. `None` when [`Outcome::spoiled_fraction`] exceeds
    /// [`MAX_SPOILED_FRACTION`], i.e. there is nothing honest to average.
    pub cpu_ns_per_period: Option<f64>,
    /// That figure over the budget in force: ≤ 1.0 is an honest thread.
    /// `None` under the same condition as `cpu_ns_per_period`.
    pub budget_used_fraction: Option<f64>,
}

impl PaceRun {
    /// Fraction of this run's periods that were spoiled — see
    /// [`Outcome::spoiled_fraction`].
    pub fn spoiled_fraction(&self) -> f64 {
        self.outcome.spoiled_fraction()
    }

    /// True when too many periods were spoiled to trust a budget-use
    /// aggregate at all — the run has no honest measurement to report,
    /// which is distinct from (and must not be confused with) having
    /// measured an over-budget thread.
    pub fn unmeasurable(&self) -> bool {
        self.budget_used_fraction.is_none()
    }

    /// Whether the thread stayed inside the budget it declared. `false`
    /// both when it measurably went over budget and when the run could
    /// not be measured at all — callers that need to tell those apart
    /// should check [`PaceRun::unmeasurable`] first.
    pub fn honored(&self) -> bool {
        self.budget_used_fraction.is_some_and(|f| f <= 1.0)
    }

    fn to_json(&self) -> Json {
        let o = &self.outcome;
        Json::obj([
            ("budget_use", Json::num(self.budget_use)),
            ("spin_margin_ns", Json::Int(self.spin_margin_ns as i64)),
            ("pure_spin", Json::Bool(self.pure_spin)),
            (
                "effective_computation_ns",
                Json::Int(self.effective_computation_ns as i64),
            ),
            ("error_ns", o.error_ns.to_json()),
            ("achieved_interval_ns", o.achieved_interval_ns.to_json()),
            ("reanchors", Json::Int(o.reanchors as i64)),
            ("late_fraction", Json::num(o.late_fraction)),
            ("cpu_fraction", Json::num(o.cpu_fraction)),
            ("wall_ns", Json::num(o.wall_ns)),
            ("period_count", Json::Int(o.periods() as i64)),
            ("spoiled_periods", Json::Int(o.spoiled_periods as i64)),
            ("spoiled_fraction", Json::num(self.spoiled_fraction())),
            (
                "cpu_ns_per_period",
                Json::num(self.cpu_ns_per_period.unwrap_or(f64::NAN)),
            ),
            (
                "budget_used_fraction",
                Json::num(self.budget_used_fraction.unwrap_or(f64::NAN)),
            ),
            ("honored_budget", Json::Bool(self.honored())),
            ("unmeasurable", Json::Bool(self.unmeasurable())),
            ("sustained", Json::Bool(o.sustained())),
        ])
    }
}

/// One reservation the pacing phase tried, and what it delivered.
#[derive(Debug, Clone)]
pub struct PaceGroup {
    pub requested: TimeConstraint,
    /// The grant probe. When it was refused, `runs` is empty and this says
    /// why.
    pub attempt: ConstraintAttempt,
    pub runs: Vec<PaceRun>,
    /// True when this reservation came from the grid finding a grantable
    /// period below TR-01's floor, rather than from the configured list.
    pub sub_floor: bool,
}

impl PaceGroup {
    fn to_json(&self) -> Json {
        Json::obj([
            ("requested", self.requested.to_json()),
            ("attempt", self.attempt.to_json()),
            ("sub_floor", Json::Bool(self.sub_floor)),
            (
                "runs",
                Json::Arr(self.runs.iter().map(PaceRun::to_json).collect()),
            ),
        ])
    }
}

/// The rule the grid appears to obey, and how well it holds.
///
/// The *shape* of the rule is hard-coded — the kernel tests `computation`
/// against a fixed range and `constraint` against `computation`, and raises
/// a small `computation` to half the `constraint` it was given — but every
/// number in it comes from this run's bisections, and the prediction is
/// checked against every grid cell. A future macOS that moves a limit
/// leaves the numbers correct and the agreement count at 100%; one that
/// changes the *shape* shows up as mispredicted cells, which is the point
/// of stating it this way rather than in prose.
#[derive(Debug, Clone)]
pub struct Model {
    /// The computation range, taken from the two `computation` bisections.
    pub min_computation_ns: u64,
    pub max_computation_ns: u64,
    pub cells: usize,
    /// Cells whose grant/reject the rule predicts.
    pub predicted: usize,
    /// Granted cells whose read-back differs from the request.
    pub clamped: usize,
    /// Of those, how many had `computation` raised to `constraint/2` with
    /// every other field left alone.
    pub clamped_to_half_constraint: usize,
}

impl Model {
    /// Whether the rule accounts for every cell in the grid.
    pub fn holds(&self) -> bool {
        self.predicted == self.cells && self.clamped_to_half_constraint == self.clamped
    }

    fn to_json(&self) -> Json {
        Json::obj([
            (
                "min_computation_ns",
                Json::Int(self.min_computation_ns as i64),
            ),
            (
                "max_computation_ns",
                Json::Int(self.max_computation_ns as i64),
            ),
            ("period_is_tested", Json::Bool(false)),
            ("cells", Json::Int(self.cells as i64)),
            ("predicted", Json::Int(self.predicted as i64)),
            (
                "mispredicted",
                Json::Int((self.cells - self.predicted) as i64),
            ),
            ("clamped", Json::Int(self.clamped as i64)),
            (
                "clamped_to_half_constraint",
                Json::Int(self.clamped_to_half_constraint as i64),
            ),
            ("holds", Json::Bool(self.holds())),
        ])
    }
}

/// What the run establishes, derived from every attempt it recorded.
#[derive(Debug, Clone)]
pub struct Verdict {
    pub attempts: usize,
    pub granted: usize,
    pub clamped: usize,
    /// Smallest period *tried* anywhere. `min_granted_period_ns` equal to
    /// this means the sweep never found a period floor — it ran out of
    /// range, not out of grants.
    pub min_attempted_period_ns: Option<u64>,
    /// Smallest granted value of each parameter, over every attempt.
    pub min_granted_period_ns: Option<u64>,
    pub min_granted_computation_ns: Option<u64>,
    pub max_granted_computation_ns: Option<u64>,
    pub min_granted_constraint_ns: Option<u64>,
    /// The smallest-period reservation granted anywhere, in full.
    pub smallest_period_grant: Option<TimeConstraint>,
    /// Distinct granted periods below TR-01's floor.
    pub sub_floor_periods_ns: Vec<u64>,
    /// Shortest period whose honest pacing run never fell behind.
    pub min_sustained_period_ns: Option<u64>,
}

impl Verdict {
    fn to_json(&self) -> Json {
        Json::obj([
            ("attempts", Json::Int(self.attempts as i64)),
            ("granted", Json::Int(self.granted as i64)),
            ("clamped", Json::Int(self.clamped as i64)),
            (
                "min_attempted_period_ns",
                opt_int(self.min_attempted_period_ns),
            ),
            ("min_granted_period_ns", opt_int(self.min_granted_period_ns)),
            (
                "min_granted_computation_ns",
                opt_int(self.min_granted_computation_ns),
            ),
            (
                "max_granted_computation_ns",
                opt_int(self.max_granted_computation_ns),
            ),
            (
                "min_granted_constraint_ns",
                opt_int(self.min_granted_constraint_ns),
            ),
            (
                "smallest_period_grant",
                match self.smallest_period_grant {
                    Some(tc) => tc.to_json(),
                    None => Json::Null,
                },
            ),
            (
                "tr01_period_floor_ns",
                Json::Int(TR01_PERIOD_FLOOR_NS as i64),
            ),
            (
                "sub_floor_periods_ns",
                int_array(&self.sub_floor_periods_ns),
            ),
            (
                "min_sustained_period_ns",
                opt_int(self.min_sustained_period_ns),
            ),
        ])
    }
}

#[derive(Debug, Clone)]
pub struct Report {
    pub grid: Vec<GridCell>,
    pub bisections: Vec<Bisection>,
    pub pacing: Vec<PaceGroup>,
    pub timebase: MachTimebase,
}

impl Report {
    /// Every `thread_policy_set` this run performed, from all three phases.
    fn attempts(&self) -> impl Iterator<Item = &ConstraintAttempt> {
        self.grid
            .iter()
            .map(|c| &c.attempt)
            .chain(self.bisections.iter().flat_map(|b| b.probes.iter()))
            .chain(self.pacing.iter().map(|g| &g.attempt))
    }

    /// The `computation` limits this run bisected: the smallest and largest
    /// values it granted at the boundary. `None` when the bisections that
    /// find them were not run.
    fn computation_limits(&self) -> Option<(u64, u64)> {
        let mut floor = None;
        let mut ceiling = None;
        for b in self.bisections.iter().filter(|b| b.axis == "computation") {
            match b.boundary {
                Some(bound) if bound.granted_above => floor = Some(bound.grant_ns),
                Some(bound) => ceiling = Some(bound.grant_ns),
                None => {}
            }
        }
        Some((floor?, ceiling?))
    }

    /// Checks the grid against the rule the boundaries imply.
    pub fn model(&self) -> Option<Model> {
        let (min_computation_ns, max_computation_ns) = self.computation_limits()?;
        let tb = self.timebase;
        // Compared in ticks, because ticks are what the kernel judged: two
        // nanosecond values inside one tick are the same request.
        let min = tb.ns_to_ticks(min_computation_ns);
        let max = tb.ns_to_ticks(max_computation_ns);

        let mut predicted = 0;
        let mut clamped = 0;
        let mut clamped_to_half_constraint = 0;
        for cell in &self.grid {
            let t = cell.attempt.requested_ticks;
            let rule =
                (min..=max).contains(&(t.computation as u64)) && t.constraint >= t.computation;
            if rule == cell.attempt.granted {
                predicted += 1;
            }
            if cell.attempt.clamped() {
                clamped += 1;
                if let Some(back) = cell.attempt.readback {
                    if back.computation as u64
                        == (t.computation as u64).max(t.constraint as u64 / 2)
                        && back.period == t.period
                        && back.constraint == t.constraint
                        && back.preemptible == t.preemptible
                    {
                        clamped_to_half_constraint += 1;
                    }
                }
            }
        }
        Some(Model {
            min_computation_ns,
            max_computation_ns,
            cells: self.grid.len(),
            predicted,
            clamped,
            clamped_to_half_constraint,
        })
    }

    pub fn verdict(&self) -> Verdict {
        let granted = || self.attempts().filter(|a| a.granted);

        let mut sub_floor: Vec<u64> = granted()
            .map(|a| a.requested.period_ns)
            .filter(|p| *p < TR01_PERIOD_FLOOR_NS)
            .collect();
        sub_floor.sort_unstable();
        sub_floor.dedup();

        let smallest_period_grant = granted()
            .min_by_key(|a| a.requested.period_ns)
            .map(|a| a.requested);

        let min_sustained_period_ns = self
            .pacing
            .iter()
            // A pure spinner holds any cadence and is not a pacing strategy,
            // so it cannot be what makes a period qualify.
            .filter(|g| {
                g.runs
                    .iter()
                    .any(|r| !r.pure_spin && r.honored() && r.outcome.sustained())
            })
            .map(|g| g.requested.period_ns)
            .min();

        Verdict {
            attempts: self.attempts().count(),
            granted: granted().count(),
            clamped: self.attempts().filter(|a| a.clamped()).count(),
            min_attempted_period_ns: self.attempts().map(|a| a.requested.period_ns).min(),
            min_granted_period_ns: granted().map(|a| a.requested.period_ns).min(),
            min_granted_computation_ns: granted().map(|a| a.requested.computation_ns).min(),
            max_granted_computation_ns: granted().map(|a| a.requested.computation_ns).max(),
            min_granted_constraint_ns: granted().map(|a| a.requested.constraint_ns).min(),
            smallest_period_grant,
            sub_floor_periods_ns: sub_floor,
            min_sustained_period_ns,
        }
    }
}

/// Applies `tc` on a fresh thread and reports what the kernel said.
fn probe(tc: TimeConstraint) -> ConstraintAttempt {
    thread::spawn(move || priority::try_time_constraint(tc))
        .join()
        .expect("policy probe thread does not panic")
}

pub fn run(cfg: &Config) -> Report {
    let grid = run_grid(cfg);
    let bisections = run_bisections(cfg);
    let mut report = Report {
        grid,
        bisections,
        pacing: Vec::new(),
        timebase: MachTimebase::get(),
    };
    if cfg.run_pacing {
        report.pacing = run_pacing(cfg, &report);
    }
    report
}

/// Phase 1: every cell of the parameter grid, one `thread_policy_set` each.
fn run_grid(cfg: &Config) -> Vec<GridCell> {
    let mut cells = Vec::new();
    for &mode in &cfg.constraint_modes {
        for &preemptible in &cfg.preemptible {
            for &period_ns in &cfg.periods_ns {
                for &computation_ns in &cfg.computations_ns {
                    let tc = TimeConstraint {
                        period_ns,
                        computation_ns,
                        constraint_ns: mode.value_ns(period_ns, computation_ns),
                        preemptible,
                    };
                    cells.push(GridCell {
                        mode,
                        attempt: probe(tc),
                    });
                }
            }
        }
    }
    cells
}

/// One bisection to perform: an axis, a range, and how a value on that axis
/// becomes a whole reservation.
struct BisectSpec {
    axis: &'static str,
    held: &'static str,
    lo_ns: u64,
    hi_ns: u64,
    make: fn(u64) -> TimeConstraint,
}

/// TR-01's sizing rule, varied on `period` — the row that reproduces the
/// 100 µs floor and therefore validates the whole sweep against the
/// published result.
fn tr01_sizing(period_ns: u64) -> TimeConstraint {
    TimeConstraint::for_interval(period_ns)
}

/// `period` alone, with a computation TR-01 knows is grantable and a
/// constraint loose enough not to interfere.
fn period_only_50us(period_ns: u64) -> TimeConstraint {
    TimeConstraint {
        period_ns,
        computation_ns: 50_000,
        constraint_ns: 1_000_000,
        preemptible: false,
    }
}

/// `period` alone at a computation well below anything TR-01 granted.
fn period_only_10us(period_ns: u64) -> TimeConstraint {
    TimeConstraint {
        period_ns,
        computation_ns: 10_000,
        constraint_ns: 1_000_000,
        preemptible: false,
    }
}

/// `period` alone with the deadline pulled in to the computation itself —
/// the shape a sub-100 µs burst pacer would actually ask for.
fn period_only_tight(period_ns: u64) -> TimeConstraint {
    TimeConstraint {
        period_ns,
        computation_ns: 50_000,
        constraint_ns: 50_000,
        preemptible: false,
    }
}

/// `computation` alone at a period TR-01 measured as comfortable.
fn computation_only_1ms(computation_ns: u64) -> TimeConstraint {
    TimeConstraint {
        period_ns: 1_000_000,
        computation_ns,
        constraint_ns: 1_000_000,
        preemptible: false,
    }
}

/// `computation` alone at a period long enough to leave room for a large
/// budget — this is the one that can find a *ceiling*.
fn computation_only_100ms(computation_ns: u64) -> TimeConstraint {
    TimeConstraint {
        period_ns: 100_000_000,
        computation_ns,
        constraint_ns: 100_000_000,
        preemptible: false,
    }
}

/// `constraint` alone, at a period and computation known to be grantable.
fn constraint_only(constraint_ns: u64) -> TimeConstraint {
    TimeConstraint {
        period_ns: 1_000_000,
        computation_ns: 50_000,
        constraint_ns,
        preemptible: false,
    }
}

/// The bisections a default run performs.
///
/// Each varies exactly one field. Ranges are wide enough that both ends are
/// expected to disagree; when they do not, that is reported rather than
/// hidden, because "no boundary in 1 µs .. 10 ms" is itself an answer.
fn default_bisections() -> [BisectSpec; 7] {
    [
        BisectSpec {
            axis: "period",
            held: "computation = period/2, constraint = period (TR-01's sizing)",
            lo_ns: 1_000,
            hi_ns: 10_000_000,
            make: tr01_sizing,
        },
        BisectSpec {
            axis: "period",
            held: "computation = 50 us, constraint = 1 ms",
            lo_ns: 1_000,
            hi_ns: 10_000_000,
            make: period_only_50us,
        },
        BisectSpec {
            axis: "period",
            held: "computation = 10 us, constraint = 1 ms",
            lo_ns: 1_000,
            hi_ns: 10_000_000,
            make: period_only_10us,
        },
        BisectSpec {
            axis: "period",
            held: "computation = constraint = 50 us",
            lo_ns: 1_000,
            hi_ns: 10_000_000,
            make: period_only_tight,
        },
        BisectSpec {
            axis: "computation",
            held: "period = constraint = 1 ms",
            lo_ns: 100,
            hi_ns: 1_000_000,
            make: computation_only_1ms,
        },
        BisectSpec {
            axis: "computation",
            held: "period = constraint = 100 ms",
            lo_ns: 1_000_000,
            hi_ns: 100_000_000,
            make: computation_only_100ms,
        },
        BisectSpec {
            axis: "constraint",
            held: "period = 1 ms, computation = 50 us",
            lo_ns: 1_000,
            hi_ns: 1_000_000,
            make: constraint_only,
        },
    ]
}

fn run_bisections(cfg: &Config) -> Vec<Bisection> {
    let tol = cfg.tolerance_ns();
    default_bisections()
        .iter()
        .map(|spec| bisect(spec, tol))
        .collect()
}

/// Narrows `spec`'s range until the two ends are `tol` apart, keeping every
/// probe.
///
/// Bisection assumes the axis has a single transition inside the range —
/// true for a kernel that compares each field against a fixed limit, and
/// checkable after the fact: the recorded probes show whether any value
/// contradicted the two ends.
fn bisect(spec: &BisectSpec, tol: u64) -> Bisection {
    let mut probes = Vec::new();
    let mut lo = spec.lo_ns;
    let mut hi = spec.hi_ns;

    let lo_attempt = probe((spec.make)(lo));
    let hi_attempt = probe((spec.make)(hi));
    let lo_granted = lo_attempt.granted;
    let hi_granted = hi_attempt.granted;
    probes.push(lo_attempt);
    probes.push(hi_attempt);

    let mut boundary = None;
    if lo_granted != hi_granted {
        while hi - lo > tol {
            let mid = lo + (hi - lo) / 2;
            let attempt = probe((spec.make)(mid));
            if attempt.granted == lo_granted {
                lo = mid;
            } else {
                hi = mid;
            }
            probes.push(attempt);
        }
        boundary = Some(if hi_granted {
            Boundary {
                reject_ns: lo,
                grant_ns: hi,
                granted_above: true,
            }
        } else {
            Boundary {
                reject_ns: hi,
                grant_ns: lo,
                granted_above: false,
            }
        });
    }

    Bisection {
        axis: spec.axis,
        held: spec.held,
        lo_ns: spec.lo_ns,
        hi_ns: spec.hi_ns,
        lo_granted,
        hi_granted,
        boundary,
        tolerance_ns: tol,
        probes,
    }
}

/// Phase 3: what a granted small-budget reservation actually delivers.
///
/// The configured (period, computation) pairs are measured, plus anything
/// the earlier phases granted below TR-01's period floor — that is the
/// case ADR 0008 is waiting on, so it is measured whenever it exists rather
/// than only when someone thought to ask for it.
fn run_pacing(cfg: &Config, so_far: &Report) -> Vec<PaceGroup> {
    let mut requested: Vec<(TimeConstraint, bool)> = Vec::new();
    for &period_ns in &cfg.pace_periods_ns {
        for &computation_ns in &cfg.pace_computations_ns {
            // A budget larger than the period is a reservation for more
            // than one core's worth of this thread; it is only worth
            // measuring where the kernel's own floor forces it, which the
            // sub-floor list below covers.
            if computation_ns > period_ns {
                continue;
            }
            requested.push((
                TimeConstraint {
                    period_ns,
                    computation_ns,
                    constraint_ns: period_ns,
                    preemptible: false,
                },
                period_ns < TR01_PERIOD_FLOOR_NS,
            ));
        }
    }
    for tc in sub_floor_grants(so_far, &requested) {
        requested.push((tc, true));
    }

    let mut groups = Vec::new();
    for (tc, sub_floor) in requested {
        let attempt = probe(tc);
        let mut runs = Vec::new();
        if attempt.granted {
            // The budget the thread is actually judged against is the one
            // the kernel put in force, which may be larger than requested.
            let effective = attempt
                .readback
                .map(|t| t.to_ns().computation_ns)
                .unwrap_or(tc.computation_ns);
            // Margins, not fractions, are what the thread actually does, so
            // they are what gets deduplicated: where the cap below binds,
            // two different fractions describe the same run and measuring
            // it twice would pad the table without adding data.
            let mut margins: Vec<u64> = cfg
                .budget_use
                .iter()
                .map(|use_fraction| {
                    // Capped at 90% of the period so the thread always
                    // sleeps: a margin covering the whole period is a
                    // different experiment, and it is the control below.
                    ((effective as f64 * use_fraction).round() as u64)
                        .max(1)
                        .min(tc.period_ns - tc.period_ns / 10)
                })
                .collect();
            if cfg.spin_control {
                margins.push(tc.period_ns);
            }
            margins.dedup();
            for margin in margins {
                runs.push(pace_one(cfg, tc, effective, margin));
            }
        }
        groups.push(PaceGroup {
            requested: tc,
            attempt,
            runs,
            sub_floor,
        });
    }
    groups
}

/// Reservations granted below TR-01's period floor that a pacer could
/// plausibly use, smallest period first, deduplicated and capped.
///
/// "Plausibly" is generous on purpose: a budget up to twice the period is
/// included, because if the kernel's computation floor is above the period
/// there is no other way to reserve at that rate, and whether the scheduler
/// tolerates the over-subscription is exactly what phase 3 is for.
fn sub_floor_grants(report: &Report, already: &[(TimeConstraint, bool)]) -> Vec<TimeConstraint> {
    let mut found: BTreeMap<(u64, u64), TimeConstraint> = BTreeMap::new();
    for attempt in report.attempts() {
        let tc = attempt.requested;
        if attempt.granted
            && tc.period_ns < TR01_PERIOD_FLOOR_NS
            && tc.computation_ns <= tc.period_ns.saturating_mul(2)
            && !already.iter().any(|(other, _)| {
                other.period_ns == tc.period_ns && other.computation_ns == tc.computation_ns
            })
        {
            found.entry((tc.period_ns, tc.computation_ns)).or_insert(tc);
        }
    }
    found.into_values().take(MAX_SUB_FLOOR_PACED).collect()
}

/// One paced run: declare `tc`, spend `spin_margin_ns` of every period
/// busy-waiting, and see what the scheduler makes of it.
///
/// The spin margin *is* the consumed budget: a spin-hybrid sleeps until
/// `deadline - margin` and busy-waits the rest, so it burns one margin per
/// period and nothing else.
fn pace_one(
    cfg: &Config,
    tc: TimeConstraint,
    effective_computation_ns: u64,
    spin_margin_ns: u64,
) -> PaceRun {
    let samples = pacing::samples_for(cfg.samples, cfg.max_run_secs, tc.period_ns);
    let warmup = cfg.warmup;
    let period_ns = tc.period_ns;

    let outcome = thread::spawn(move || {
        // Re-declared on this thread: a reservation is a per-thread
        // attribute and the probe's thread is long gone.
        let _ = priority::try_time_constraint(tc);
        pacing::pace(
            Method::SpinHybrid,
            period_ns,
            spin_margin_ns,
            warmup,
            samples,
        )
    })
    .join()
    .expect("pacing thread does not panic");

    let (cpu_ns_per_period, budget_used_fraction) =
        budget_from_outcome(&outcome, effective_computation_ns);
    PaceRun {
        budget_use: spin_margin_ns as f64 / effective_computation_ns.max(1) as f64,
        spin_margin_ns,
        pure_spin: spin_margin_ns >= period_ns,
        effective_computation_ns,
        cpu_ns_per_period,
        budget_used_fraction,
        outcome,
    }
}

/// The budget-use aggregate a paced run reports, or the refusal to report
/// one. Pure function of the outcome so the spoiled-period exclusion and
/// the [`MAX_SPOILED_FRACTION`] refusal can be tested without spinning a
/// real thread.
fn budget_from_outcome(
    outcome: &Outcome,
    effective_computation_ns: u64,
) -> (Option<f64>, Option<f64>) {
    if outcome.spoiled_fraction() > MAX_SPOILED_FRACTION {
        return (None, None);
    }
    let Some(cpu_ns_per_period) = outcome.honest_cpu_ns_per_period() else {
        return (None, None);
    };
    let budget_used_fraction = cpu_ns_per_period / effective_computation_ns.max(1) as f64;
    (Some(cpu_ns_per_period), Some(budget_used_fraction))
}

// ---------------------------------------------------------------- rendering

pub fn render_text(report: &Report) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "mach time-constraint parameter sweep\n\
         timebase {}/{} ({:.3} ns per tick); TR-01's measured period floor was {}\n",
        report.timebase.numer,
        report.timebase.denom,
        report.timebase.tick_ns(),
        fmt_ns(TR01_PERIOD_FLOOR_NS as f64),
    ));

    render_grid(report, &mut out);
    render_bisections(report, &mut out);
    render_model(report, &mut out);
    render_pacing(report, &mut out);
    render_verdict(report, &mut out);
    out
}

fn render_grid(report: &Report, out: &mut String) {
    out.push_str(
        "\n1. grant map — thread_policy_set(THREAD_TIME_CONSTRAINT_POLICY)\n   \
         o = granted, ! = granted but read back changed, . = rejected\n",
    );

    let periods = distinct(report.grid.iter().map(|c| c.attempt.requested.period_ns));
    let computations = distinct(
        report
            .grid
            .iter()
            .map(|c| c.attempt.requested.computation_ns),
    );
    let mut blocks: Vec<(ConstraintMode, bool)> = report
        .grid
        .iter()
        .map(|c| (c.mode, c.attempt.requested.preemptible))
        .collect();
    blocks.dedup();

    for (mode, preemptible) in blocks {
        out.push_str(&format!(
            "\n   constraint = {}, preemptible = {}\n",
            mode.name(),
            if preemptible { "yes" } else { "no" }
        ));
        out.push_str(&format!("{:>12}", "computation:"));
        for c in &computations {
            out.push_str(&format!("{:>8}", short_ns(*c)));
        }
        out.push('\n');
        for p in &periods {
            out.push_str(&format!("{:>12}", short_ns(*p)));
            for c in &computations {
                let cell = report.grid.iter().find(|g| {
                    g.mode == mode
                        && g.attempt.requested.preemptible == preemptible
                        && g.attempt.requested.period_ns == *p
                        && g.attempt.requested.computation_ns == *c
                });
                let mark = match cell {
                    Some(g) if g.attempt.clamped() => "!",
                    Some(g) if g.attempt.granted => "o",
                    Some(_) => ".",
                    None => " ",
                };
                out.push_str(&format!("{mark:>8}"));
            }
            out.push('\n');
        }
    }

    let mut reasons: BTreeMap<&str, usize> = BTreeMap::new();
    for cell in &report.grid {
        if !cell.attempt.granted {
            *reasons
                .entry(cell.attempt.kern_return_text.as_str())
                .or_default() += 1;
        }
    }
    let granted = report.grid.iter().filter(|c| c.attempt.granted).count();
    out.push_str(&format!(
        "\n   {} of {} cells granted\n",
        granted,
        report.grid.len()
    ));
    for (reason, count) in reasons {
        out.push_str(&format!("   {count} rejected with {reason}\n"));
    }
}

fn render_bisections(report: &Report, out: &mut String) {
    out.push_str("\n2. boundaries — one axis at a time, everything else fixed\n");
    for b in &report.bisections {
        out.push_str(&format!("\n   {} varied; {}\n", b.axis, b.held));
        match b.boundary {
            Some(bound) => {
                let (first, second) = if bound.granted_above {
                    ("rejected at", "granted at")
                } else {
                    ("granted at", "rejected at")
                };
                let (a, b_val) = if bound.granted_above {
                    (bound.reject_ns, bound.grant_ns)
                } else {
                    (bound.grant_ns, bound.reject_ns)
                };
                // A tick-wide bracket often formats identically on both
                // sides; fall back to raw nanoseconds rather than print
                // "X -> X" and look like a bug.
                let (lo_text, hi_text) = if fmt_ns(a as f64) == fmt_ns(b_val as f64) {
                    (format!("{a} ns"), format!("{b_val} ns"))
                } else {
                    (fmt_ns(a as f64), fmt_ns(b_val as f64))
                };
                out.push_str(&format!(
                    "     {first} {lo_text} -> {second} {hi_text}   \
                     ({} probes over {} .. {}, +/-{})\n",
                    b.probes.len(),
                    fmt_ns(b.lo_ns as f64),
                    fmt_ns(b.hi_ns as f64),
                    fmt_ns(b.tolerance_ns as f64),
                ));
            }
            None => out.push_str(&format!(
                "     no boundary: {} across {} .. {}\n",
                if b.lo_granted { "granted" } else { "rejected" },
                fmt_ns(b.lo_ns as f64),
                fmt_ns(b.hi_ns as f64),
            )),
        }
    }
}

fn render_model(report: &Report, out: &mut String) {
    out.push_str("\n3. the rule these cells fit\n");
    let Some(m) = report.model() else {
        out.push_str("   (needs both computation bisections; not derivable from this run)\n");
        return;
    };
    out.push_str(&format!(
        "   granted  <=>  {} <= computation <= {}  and  constraint >= computation\n\
         \x20                (period is never tested)\n",
        fmt_ns(m.min_computation_ns as f64),
        fmt_ns(m.max_computation_ns as f64),
    ));
    out.push_str(&format!(
        "   predicts {} of {} grid cells{}\n",
        m.predicted,
        m.cells,
        if m.predicted == m.cells {
            ""
        } else {
            "  <- the rule does NOT fit this kernel"
        },
    ));
    out.push_str(&format!(
        "   read-back: {} granted cells came back changed; in {} of those the\n\
         \x20             computation was raised to constraint/2 with nothing else moved\n",
        m.clamped, m.clamped_to_half_constraint,
    ));
}

fn render_pacing(report: &Report, out: &mut String) {
    out.push_str(
        "\n4. pacing under a declared budget — spin-hybrid, time-constrained\n   \
         'used' is measured CPU per period over the budget in force\n",
    );
    if report.pacing.is_empty() {
        out.push_str("   (not run)\n");
        return;
    }
    for group in &report.pacing {
        let tc = group.requested;
        let in_force = group
            .runs
            .first()
            .map(|r| r.effective_computation_ns)
            .unwrap_or(tc.computation_ns);
        out.push_str(&format!(
            "\n   period {} computation {} constraint {}{}{}\n",
            fmt_ns(tc.period_ns as f64),
            fmt_ns(tc.computation_ns as f64),
            fmt_ns(tc.constraint_ns as f64),
            if in_force != tc.computation_ns {
                format!("  (budget in force {})", fmt_ns(in_force as f64))
            } else {
                String::new()
            },
            if group.sub_floor {
                "  [below TR-01's floor]"
            } else {
                ""
            },
        ));
        if !group.attempt.granted {
            out.push_str(&format!(
                "     not measured: {}\n",
                group.attempt.kern_return_text
            ));
            continue;
        }
        for run in &group.runs {
            let o = &run.outcome;
            out.push_str(&format!(
                "     budget use {:.2}  margin {:<11} {}{}\n",
                run.budget_use,
                fmt_ns(run.spin_margin_ns as f64),
                o.error_ns.render_ns(),
                if run.pure_spin {
                    "  [never sleeps]"
                } else {
                    ""
                },
            ));
            out.push_str(&format!(
                "     {:<31} achieved={} reanchors={} cpu={:.3} spoiled={}/{} ({:.0}%)\n",
                "",
                fmt_ns(o.achieved_interval_ns.p50),
                o.reanchors,
                o.cpu_fraction,
                o.spoiled_periods,
                o.periods(),
                run.spoiled_fraction() * 100.0,
            ));
            out.push_str(&format!(
                "     {:<31} {}\n",
                "",
                match run.budget_used_fraction {
                    Some(used) => format!(
                        "used={used:.2} ({})",
                        if run.honored() {
                            "honored"
                        } else {
                            "over budget"
                        }
                    ),
                    None => format!(
                        "used=n/a — {:.0}% of periods spoiled, over the {:.0}% \
                         refuse-to-report line: no trustworthy measurement",
                        run.spoiled_fraction() * 100.0,
                        MAX_SPOILED_FRACTION * 100.0,
                    ),
                },
            ));
        }
    }
}

fn render_verdict(report: &Report, out: &mut String) {
    let v = report.verdict();
    out.push_str("\n5. what this run establishes\n");
    out.push_str(&format!(
        "   {} thread_policy_set attempts, {} granted, {} clamped on read-back\n",
        v.attempts, v.granted, v.clamped
    ));
    let no_period_floor =
        v.min_granted_period_ns.is_some() && v.min_granted_period_ns == v.min_attempted_period_ns;
    out.push_str(&format!(
        "   smallest granted period:      {}{}\n",
        opt_ns(v.min_granted_period_ns),
        if no_period_floor {
            " — also the smallest tried, so no period floor was found"
        } else {
            ""
        },
    ));
    out.push_str(&format!(
        "   granted computation range:    {} .. {}\n",
        opt_ns(v.min_granted_computation_ns),
        opt_ns(v.max_granted_computation_ns)
    ));
    out.push_str(&format!(
        "   smallest granted constraint:  {}\n",
        opt_ns(v.min_granted_constraint_ns)
    ));
    if let Some(tc) = v.smallest_period_grant {
        out.push_str(&format!(
            "   that period was granted as: period {} computation {} constraint {}\n",
            fmt_ns(tc.period_ns as f64),
            fmt_ns(tc.computation_ns as f64),
            fmt_ns(tc.constraint_ns as f64),
        ));
    }
    if v.sub_floor_periods_ns.is_empty() {
        out.push_str(&format!(
            "   no period below {} was granted under any parameterization tried\n",
            fmt_ns(TR01_PERIOD_FLOOR_NS as f64)
        ));
    } else {
        out.push_str(&format!(
            "   periods granted below TR-01's floor: {}\n",
            v.sub_floor_periods_ns
                .iter()
                .map(|p| fmt_ns(*p as f64))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    out.push_str(&format!(
        "   shortest period paced without falling behind, inside budget: {}\n",
        opt_ns(v.min_sustained_period_ns)
    ));
}

pub fn to_json(report: &Report) -> Json {
    Json::obj([
        (
            "timebase",
            Json::obj([
                ("numer", Json::Int(report.timebase.numer as i64)),
                ("denom", Json::Int(report.timebase.denom as i64)),
                ("tick_ns", Json::num(report.timebase.tick_ns())),
            ]),
        ),
        (
            "grid",
            Json::Arr(report.grid.iter().map(GridCell::to_json).collect()),
        ),
        (
            "bisections",
            Json::Arr(report.bisections.iter().map(Bisection::to_json).collect()),
        ),
        (
            "pacing",
            Json::Arr(report.pacing.iter().map(PaceGroup::to_json).collect()),
        ),
        (
            "model",
            match report.model() {
                Some(m) => m.to_json(),
                None => Json::Null,
            },
        ),
        ("verdict", report.verdict().to_json()),
    ])
}

/// Sorted distinct values, for grid axes.
fn distinct(values: impl Iterator<Item = u64>) -> Vec<u64> {
    let mut v: Vec<u64> = values.collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// Compact duration for table headers: `50us`, `1ms`, `3.7us`.
fn short_ns(ns: u64) -> String {
    let (scaled, unit) = if ns < 1_000 {
        (ns as f64, "ns")
    } else if ns < 1_000_000 {
        (ns as f64 / 1e3, "us")
    } else if ns < 1_000_000_000 {
        (ns as f64 / 1e6, "ms")
    } else {
        (ns as f64 / 1e9, "s")
    };
    if (scaled - scaled.round()).abs() < 0.05 {
        format!("{:.0}{unit}", scaled.round())
    } else {
        format!("{scaled:.1}{unit}")
    }
}

fn opt_ns(v: Option<u64>) -> String {
    match v {
        Some(v) => fmt_ns(v as f64),
        None => "none".to_string(),
    }
}

fn opt_int(v: Option<u64>) -> Json {
    match v {
        Some(v) => Json::Int(v as i64),
        None => Json::Null,
    }
}

fn int_array(values: &[u64]) -> Json {
    Json::Arr(values.iter().map(|v| Json::Int(*v as i64)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quick_config() -> Config {
        Config {
            periods_ns: vec![10_000, 1_000_000],
            computations_ns: vec![10_000, 500_000],
            constraint_modes: vec![ConstraintMode::EqPeriod],
            preemptible: vec![false],
            pace_periods_ns: vec![1_000_000],
            pace_computations_ns: vec![100_000],
            budget_use: vec![0.5],
            spin_control: false,
            samples: 300,
            warmup: 20,
            max_run_secs: 0.3,
            bisect_tolerance_ns: 10_000,
            run_pacing: false,
        }
    }

    #[test]
    fn constraint_modes_produce_the_documented_values() {
        let (p, c) = (1_000_000, 50_000);
        assert_eq!(ConstraintMode::EqComputation.value_ns(p, c), 50_000);
        assert_eq!(ConstraintMode::HalfPeriod.value_ns(p, c), 500_000);
        assert_eq!(ConstraintMode::EqPeriod.value_ns(p, c), 1_000_000);
        assert_eq!(ConstraintMode::TwicePeriod.value_ns(p, c), 2_000_000);
        // Never zero: a zero field is a different request from a small one.
        assert_eq!(ConstraintMode::HalfPeriod.value_ns(1, 1), 1);
    }

    #[test]
    fn tolerance_defaults_to_one_tick() {
        let cfg = Config {
            bisect_tolerance_ns: 0,
            ..quick_config()
        };
        let tick = MachTimebase::get().tick_ns().ceil() as u64;
        assert_eq!(cfg.tolerance_ns(), tick.max(1));
        assert_eq!(quick_config().tolerance_ns(), 10_000);
    }

    #[test]
    fn the_grid_covers_every_combination() {
        let cfg = Config {
            constraint_modes: vec![
                ConstraintMode::EqComputation,
                ConstraintMode::HalfPeriod,
                ConstraintMode::EqPeriod,
                ConstraintMode::TwicePeriod,
            ],
            preemptible: vec![false, true],
            ..quick_config()
        };
        let cells = run_grid(&cfg);
        assert_eq!(cells.len(), 2 * 2 * 4 * 2);
        // Every cell is a real call: rejected ones must leave nothing
        // behind, granted ones must be in force.
        for cell in &cells {
            assert_eq!(cell.attempt.granted, cell.attempt.readback.is_some());
        }
    }

    #[test]
    fn tr01s_period_floor_is_reproduced() {
        // The published TR-01 result: with computation = period/2 and
        // constraint = period, the boundary sits at 100 us. If this ever
        // fails, the sweep is measuring a different kernel from the one
        // ADR 0008 was written against.
        let spec = &default_bisections()[0];
        let b = bisect(spec, 1_000);
        let bound = b.boundary.expect("a boundary exists in 1 us .. 10 ms");
        assert!(bound.granted_above);
        assert!(
            (bound.grant_ns as i64 - TR01_PERIOD_FLOOR_NS as i64).abs() <= 2_000,
            "boundary at {} ns",
            bound.grant_ns
        );
    }

    #[test]
    fn a_bisection_with_no_boundary_says_so() {
        // Both ends rejected: a period range swept at a computation the
        // kernel will not take at any period.
        let spec = BisectSpec {
            axis: "period",
            held: "computation = 0",
            lo_ns: 1_000,
            hi_ns: 10_000_000,
            make: |period_ns| TimeConstraint {
                period_ns,
                computation_ns: 0,
                constraint_ns: 0,
                preemptible: false,
            },
        };
        let b = bisect(&spec, 1_000);
        assert_eq!(b.lo_granted, b.hi_granted);
        assert!(b.boundary.is_none());
        assert_eq!(b.probes.len(), 2);
    }

    #[test]
    fn a_paced_run_reports_its_budget_use() {
        let cfg = Config {
            run_pacing: true,
            ..quick_config()
        };
        // 100 us of budget in a 1 ms period, half of it spent.
        let tc = TimeConstraint {
            period_ns: 1_000_000,
            computation_ns: 100_000,
            constraint_ns: 1_000_000,
            preemptible: false,
        };
        let run = pace_one(&cfg, tc, tc.computation_ns, 50_000);
        assert_eq!(run.budget_use, 0.5);
        assert!(!run.pure_spin);
        // `cargo test` runs this on a loaded machine, where some wakeups
        // can overshoot their deadline and spoil that period's spin phase
        // (R-14). Excluding spoiled periods from the aggregate (rather
        // than R-13's fix of widening this band) is what makes the honest
        // case below reliable; on a machine loaded enough to spoil most of
        // the run there is nothing honest to average, and refusing to
        // report is the other correct outcome — never a diluted, quietly
        // wrong number.
        match run.budget_used_fraction {
            Some(used) => {
                // Spinning half the declared budget must read back as
                // roughly half — the honesty check the whole phase turns
                // on.
                assert!((0.2..0.9).contains(&used), "used {used}");
                assert!(run.honored());
            }
            None => {
                assert!(
                    run.spoiled_fraction() > MAX_SPOILED_FRACTION,
                    "refused to report at spoiled_fraction {} without exceeding the {} line",
                    run.spoiled_fraction(),
                    MAX_SPOILED_FRACTION,
                );
            }
        }
    }

    #[test]
    fn spoiled_periods_are_excluded_not_averaged_in_as_zeros() {
        // 10 periods, 3 spoiled (their wakeup already overshot the
        // deadline, so their spin phase never ran and they burned ~0
        // CPU). The 7 honest periods spent 50_000 ns each: cpu_ns totals
        // 350_000. The old shape of this bug — dividing by every period,
        // spoiled or not — would report 350_000 / 10 = 35_000 ns/period,
        // a confident, wrong, low number of exactly the kind R-13's
        // 0.125-against-0.5 CI failure turned out to be. Dividing by the
        // 7 honest periods instead recovers the true 50_000.
        let outcome = synthetic_outcome(10, 3, 350_000.0);
        assert_eq!(outcome.spoiled_periods, 3);
        assert_eq!(outcome.honest_periods(), 7);

        let (cpu_ns_per_period, budget_used_fraction) = budget_from_outcome(&outcome, 100_000);
        assert_eq!(cpu_ns_per_period, Some(50_000.0));
        assert_eq!(budget_used_fraction, Some(0.5));
    }

    #[test]
    fn heavy_spoilage_refuses_to_report_rather_than_lie() {
        // 10 periods, 6 spoiled: over MAX_SPOILED_FRACTION. There is no
        // honest measurement to report, so the aggregate must come back
        // `None` rather than a plausible-looking number averaged over the
        // 4 survivors.
        let outcome = synthetic_outcome(10, 6, 200_000.0);
        assert!(outcome.spoiled_fraction() > MAX_SPOILED_FRACTION);

        let (cpu_ns_per_period, budget_used_fraction) = budget_from_outcome(&outcome, 100_000);
        assert_eq!(cpu_ns_per_period, None);
        assert_eq!(budget_used_fraction, None);
    }

    /// Builds an `Outcome` by hand rather than by pacing a real thread, so
    /// the spoiled-period exclusion and refusal threshold can be tested
    /// deterministically instead of waiting for a real overshoot.
    fn synthetic_outcome(periods: usize, spoiled: usize, cpu_ns: f64) -> Outcome {
        let dummy = crate::stats::Summary {
            n: periods,
            min: 0.0,
            p50: 0.0,
            p90: 0.0,
            p99: 0.0,
            max: 0.0,
            mean: 0.0,
            stddev: 0.0,
        };
        Outcome {
            error_ns: dummy.clone(),
            achieved_interval_ns: dummy,
            reanchors: 0,
            late_fraction: 0.0,
            cpu_fraction: 0.0,
            cpu_ns,
            wall_ns: periods as f64 * 100_000.0,
            spoiled_periods: spoiled,
        }
    }

    #[test]
    fn a_full_run_renders_and_serializes() {
        let cfg = Config {
            run_pacing: true,
            ..quick_config()
        };
        let report = run(&cfg);
        assert!(!report.grid.is_empty());
        assert_eq!(report.bisections.len(), 7);
        assert_eq!(report.pacing.len(), 1);

        let text = render_text(&report);
        for section in [
            "grant map",
            "boundaries",
            "the rule",
            "pacing",
            "establishes",
        ] {
            assert!(text.contains(section), "missing {section} in:\n{text}");
        }
        let json = to_json(&report).to_pretty_string();
        assert!(json.contains("\"kern_return_text\""));
        assert!(json.contains("\"budget_used_fraction\""));
        assert!(json.contains("\"verdict\""));
    }

    #[test]
    fn the_rule_derived_from_the_boundaries_fits_the_grid() {
        // The grid and the bisections are independent measurements: the
        // bisections find the computation limits, and the rule built from
        // them has to predict every grid cell's grant or rejection. When
        // this fails, macOS has changed the shape of the check and the
        // findings doc needs rewriting, not just its numbers.
        let cfg = Config {
            periods_ns: vec![10_000, 100_000, 1_000_000],
            computations_ns: vec![10_000, 50_000, 100_000],
            constraint_modes: vec![ConstraintMode::EqComputation, ConstraintMode::EqPeriod],
            bisect_tolerance_ns: 0,
            ..quick_config()
        };
        let report = run(&cfg);
        let model = report.model().expect("both computation bisections ran");
        assert_eq!(
            model.predicted,
            model.cells,
            "rule mispredicted {} cells",
            model.cells - model.predicted
        );
        assert_eq!(model.clamped, model.clamped_to_half_constraint);
        assert!(model.holds());
    }

    #[test]
    fn the_verdict_only_counts_attempts_that_happened() {
        let report = run(&quick_config());
        let v = report.verdict();
        assert_eq!(v.attempts, report.attempts().count());
        assert!(v.granted <= v.attempts);
        // Every granted period is at least the smallest one reported.
        for attempt in report.attempts().filter(|a| a.granted) {
            assert!(attempt.requested.period_ns >= v.min_granted_period_ns.unwrap());
        }
    }

    #[test]
    fn short_ns_stays_compact() {
        assert_eq!(short_ns(500), "500ns");
        assert_eq!(short_ns(3_704), "3.7us");
        assert_eq!(short_ns(100_000), "100us");
        assert_eq!(short_ns(1_000_000), "1ms");
        assert_eq!(short_ns(2_500_000), "2.5ms");
    }
}
