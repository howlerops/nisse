//! The promotion gate report: for one strategy version, each gate as `pass`, `fail` or
//! `not_evaluated`, with the figures behind it. `not_evaluated` is never a pass.
//!
//! Loading ([`load_inputs`]) and judging ([`build_report`]) are separate, so the judging is
//! pure and tested without a database. Rules: `docs/phases/phase-5.md`, "Gate report".

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use nisse_core::nautilus::UnixNanos;
use nisse_core::{EvalScore, StrategyVersionId, SubjectType};
use nisse_store::StoreError;
use nisse_store::tables::scoring::{self, TrialWithResult};
use nisse_store::tables::{account_equity, eval_score, trial_registry};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::{Value, json};
use tokio_postgres::GenericClient;

use crate::EvalError;
use crate::gates::Gates;
use crate::stats::bootstrap::{self, BootstrapConfig};
use crate::stats::{cv, dsr, moments, pbo, tracking};

/// The `eval_version` of the scores a report writes. `gate-v2` replaces `gate-v1`: the trial
/// budget and the deflated Sharpe now count the selecting trials (see `scoring`), and the tracking
/// gate's value is the worst error over every judged stretch and remembered failure, so scores
/// written under `gate-v1` must not be mixed with these.
pub const EVAL_VERSION: &str = "gate-v2";

/// How many distinct rules the risk gate writes for every order: an order with fewer on
/// record was sent without the full set of checks. Taken from the risk crate so it cannot
/// drift from the gate.
#[allow(
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    reason = "a handful of rules"
)]
const GATE_RULES: i64 = nisse_risk::rule::ALL.len() as i64;

/// The fewest holdout sessions a holdout run may be judged on.
pub const MIN_HOLDOUT_SESSIONS: u64 = 60;

/// The fewest sessions with a non-zero return the holdout baseline may have. A short baseline has
/// a noisy Sharpe ratio, so a threshold drawn from it would be arbitrary. The flat warm-up is not
/// counted.
pub const MIN_BASELINE_SESSIONS: usize = 252;

/// Fewest paired sessions the tracking gate judges. Two flat series a few days long would
/// otherwise pass.
pub const MIN_TRACKING_SESSIONS: usize = 20;

/// Most equity rows after a tracking run's last session before the run is too old to judge by.
pub const MAX_TRACKING_LAG_SESSIONS: usize = 5;

/// The verdict on one gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateStatus {
    Pass,
    Fail,
    NotEvaluated,
}

impl GateStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::NotEvaluated => "not_evaluated",
        }
    }

    /// The score row value: 1 pass, 0 fail, -1 not evaluated.
    const fn score(self) -> f64 {
        match self {
            Self::Pass => 1.0,
            Self::Fail => 0.0,
            Self::NotEvaluated => -1.0,
        }
    }
}

/// One gate's verdict and the figures behind it.
#[derive(Debug, Clone, PartialEq)]
pub struct GateResult {
    pub name: &'static str,
    pub status: GateStatus,
    /// The measured figure, when there is one.
    pub value: Option<f64>,
    /// What it is compared with.
    pub threshold: Option<f64>,
    /// One plain sentence: why it passed, failed or could not be evaluated.
    pub note: String,
}

/// One backtest trial as the report uses it.
#[derive(Debug, Clone, PartialEq)]
pub struct TrialSeries {
    pub trial_id: i64,
    pub strategy_version_id: StrategyVersionId,
    pub holdout: bool,
    /// The daily returns, when the stored result has a complete series (every element a number
    /// and `returns_complete` true).
    pub returns: Option<Vec<f64>>,
    pub data_snapshot_id: String,
    pub requested_start: u64,
    pub requested_end: u64,
    /// The stored summary, passed through to the report.
    pub summary: Value,
    /// Whether the build that produced the run had uncommitted changes. `None` when not
    /// recorded.
    pub dirty_build: Option<bool>,
    /// The holdout boundary the run was made under, as `YYYY-MM-DD`.
    pub holdout_start: Option<String>,
    /// The last bar's time, in nanoseconds.
    pub data_end: Option<u64>,
    /// How many of the returns are holdout sessions (the tail of the series).
    pub holdout_sessions: Option<u64>,
    /// How the risk gate left the run at its end: `normal`, `halved` or `flat`.
    pub final_drawdown_mode: Option<String>,
    /// The cost model of the run, as stored (`Null` when absent).
    pub costs: Value,
    /// The symbols of the run, as stored (`Null` when absent).
    pub symbols: Value,
    /// The hash of the risk limits file the run used. `None` when not recorded.
    pub limits_hash: Option<String>,
    /// The starting cash of the run, as a decimal string. `None` when not recorded.
    pub starting_cash: Option<String>,
    /// The seed of the run. `None` when not recorded.
    pub seed: Option<u64>,
    /// The bar file the run read. `None` when not recorded (or no file was named).
    pub bars_file: Option<String>,
}

impl TrialSeries {
    /// Reads a stored trial. A result without a field (older rows) gives `returns: None`, an
    /// empty snapshot id, zeros and `None`s: such a trial can still be counted but is never
    /// used in statistics (see [`TrialSeries::usable`]).
    #[must_use]
    pub fn from_stored(trial: &TrialWithResult) -> Self {
        let result = &trial.result;
        Self {
            trial_id: trial.trial_id,
            strategy_version_id: trial.strategy_version_id,
            holdout: trial.holdout,
            returns: parse_returns(result),
            data_snapshot_id: result
                .get("data_snapshot_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            requested_start: result
                .get("requested_start")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            requested_end: result
                .get("requested_end")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            summary: result.get("summary").cloned().unwrap_or(Value::Null),
            dirty_build: result.get("dirty_build").and_then(Value::as_bool),
            holdout_start: result
                .get("holdout_start")
                .and_then(Value::as_str)
                .map(str::to_owned),
            data_end: result.get("data_end").and_then(Value::as_u64),
            holdout_sessions: result.get("holdout_sessions").and_then(Value::as_u64),
            final_drawdown_mode: result
                .get("final_drawdown_mode")
                .and_then(Value::as_str)
                .map(str::to_owned),
            costs: result.get("costs").cloned().unwrap_or(Value::Null),
            symbols: result.get("symbols").cloned().unwrap_or(Value::Null),
            limits_hash: stored_text(result, "limits_hash"),
            starting_cash: stored_text(result, "starting_cash"),
            seed: result.get("seed").and_then(Value::as_u64),
            bars_file: stored_text(result, "bars_file"),
        }
    }

    /// Whether the trial may be used in statistics, or the fixed reason it may not. A holdout
    /// run needs only a recorded end; an ordinary run must end before the holdout boundary.
    pub fn usable(&self, gates: &Gates) -> Result<(), &'static str> {
        const DATA_END: &str = "its data reaches into the holdout, or its end is not recorded";
        if self.returns.is_none() {
            return Err("no complete return series");
        }
        if self.dirty_build != Some(false) {
            return Err("dirty build, or the build state is not recorded");
        }
        let boundary = gates.holdout_start_text();
        if self.holdout_start.as_deref() != Some(boundary.as_str()) {
            return Err("run under a different holdout boundary, or none recorded");
        }
        let Some(start) = gates.holdout_boundary() else {
            return Err("the holdout boundary is out of range");
        };
        if self.holdout {
            return if self.data_end.is_some() {
                Ok(())
            } else {
                Err(DATA_END)
            };
        }
        match self.data_end {
            Some(end) if end < start.as_u64() => Ok(()),
            _ => Err(DATA_END),
        }
    }
}

/// A stored string field, or `None` when absent or not a string.
fn stored_text(result: &Value, key: &str) -> Option<String> {
    result.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// The returns array when the result says it is complete and every element is a number.
fn parse_returns(result: &Value) -> Option<Vec<f64>> {
    if result.get("returns_complete").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    result
        .get("returns")?
        .as_array()?
        .iter()
        .map(Value::as_f64)
        .collect()
}

/// Everything the report is computed from.
#[derive(Debug, Clone, PartialEq)]
pub struct ReportInputs {
    pub version: StrategyVersionId,
    pub gates: Gates,
    /// Every registered trial, of every kind. Reported, not judged.
    pub lifetime_trials: u64,
    /// Trials that can select a strategy: backtests and shadow runs, without tracking runs. What
    /// the trial budget and the deflated Sharpe count.
    pub selection_trials: u64,
    /// Holdout trials registered, all versions.
    pub holdout_looks: u64,
    /// Every backtest trial with a stored result, in trial id order.
    pub trials: Vec<TrialSeries>,
    /// `(failed, scored)` from `replay_failures`.
    pub replay: (u64, u64),
    pub risk_breaches: u64,
    /// Orders of this version sent beyond the intent. Zero means the risk gate has nothing to
    /// judge.
    pub sent_orders: u64,
    /// What the tracking gate judges. `None` when there is no tracking run, when no engine run has
    /// two equity rows, or when the current run has fewer than two and no earlier run is out of
    /// band (see [`load_inputs`]).
    pub live: Option<TrackingInput>,
}

/// One gap-free run of paired sessions: the engine's and the tracking run's returns over the same
/// sessions, from `first` to `last`. A stretch has at least one pair.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackingStretch {
    /// The first paired session.
    pub first: NaiveDate,
    /// The last paired session.
    pub last: NaiveDate,
    /// The engine's returns, one per paired session, ascending.
    pub live: Vec<f64>,
    /// The tracking run's returns for the same sessions.
    pub backtest: Vec<f64>,
}

/// A stretch of paired sessions that was out of band in a tracking run: the judged figures of
/// [`TrackingStretch`] and the tracking error and largest gap that put it out of band.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackingFailure {
    /// The first paired session of the stretch.
    pub first: NaiveDate,
    /// The last paired session of the stretch.
    pub last: NaiveDate,
    /// The number of paired sessions in the stretch.
    pub sessions: usize,
    /// The stretch's annualised tracking error.
    pub tracking_error: f64,
    /// The stretch's largest gap between the two compounded curves.
    pub max_gap: f64,
}

/// What the tracking gate judges: the current engine run's daily returns and the usable tracking
/// run's over the same sessions, and what is needed to say whether the comparison is sound.
///
/// The tracking run is the newest one that is usable for the current run (see [`load_inputs`]).
/// When none is, the series are empty, `lag_sessions` and `leading_skipped` are 0, and `unusable`
/// says why the newest run is not usable. When the current run has fewer than two equity rows the
/// series are empty too, and the input exists only to carry `earlier_failures`.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackingInput {
    /// `paper` or `live`: whose equity was read.
    pub environment: &'static str,
    /// The gap-free runs of paired sessions, oldest first (see [`pair_tracking`]). Empty when
    /// nothing could be paired.
    pub stretches: Vec<TrackingStretch>,
    /// The sessions that could not be paired, ascending (see [`pair_tracking`]).
    pub gaps: Vec<NaiveDate>,
    /// Equity rows left out before the comparison starts: the leading sessions before the engine
    /// first traded (see [`pair_tracking`]), and for a run that began with a change of universe
    /// the rows of its first month (see [`segments`]).
    pub leading_skipped: usize,
    /// Equity rows dated after the tracking run's last session, among the rows compared.
    pub lag_sessions: usize,
    /// `None` when a usable tracking run was found. Otherwise the fixed reason the newest tracking
    /// run is not usable: it has uncommitted changes in its build, it does not have the candidate's
    /// inputs or start date, or it does not have the symbols the engine trades.
    pub unusable: Option<&'static str>,
    /// Why the series could not be read at all (a malformed or incomplete tracking result).
    pub unreadable: bool,
    /// Out-of-band stretches remembered from the other engine runs, without repeats (see
    /// [`load_inputs`]): first every earlier run's (oldest run first, each against the tracking
    /// runs with that run's symbols), then the other usable tracking runs' against the current run.
    /// A failure is remembered across runs: any entry here fails the gate, whatever the current
    /// run's stretches are.
    pub earlier_failures: Vec<TrackingFailure>,
}

/// The report for one strategy version.
#[derive(Debug, Clone, PartialEq)]
pub struct GateReport {
    pub version: StrategyVersionId,
    /// The trial the statistical gates were computed on.
    pub candidate_trial_id: Option<i64>,
    pub gates: Vec<GateResult>,
    /// Figures that inform but do not gate.
    pub info: Value,
}

impl GateReport {
    /// Every gate is `Pass`. `NotEvaluated` is never a pass.
    #[must_use]
    pub fn all_pass(&self) -> bool {
        self.gates.iter().all(|g| g.status == GateStatus::Pass)
    }

    /// No gate is `Fail` (some may be `NotEvaluated`).
    #[must_use]
    pub fn none_failed(&self) -> bool {
        self.gates.iter().all(|g| g.status != GateStatus::Fail)
    }

    /// The report as JSON. Non-finite numbers are null.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "strategy_version_id": self.version.0,
            "candidate_trial_id": self.candidate_trial_id,
            "all_pass": self.all_pass(),
            "gates": self.gates.iter().map(gate_json).collect::<Vec<Value>>(),
            "info": self.info.clone(),
        })
    }
}

fn gate_json(gate: &GateResult) -> Value {
    json!({
        "name": gate.name,
        "status": gate.status.as_str(),
        "value": finite(gate.value),
        "threshold": finite(gate.threshold),
        "note": gate.note,
    })
}

/// A finite number as JSON, or null.
fn finite(value: Option<f64>) -> Value {
    value
        .filter(|v| v.is_finite())
        .map_or(Value::Null, Value::from)
}

/// Judges every gate. Pure and deterministic: the bootstrap is seeded from
/// `gates.bootstrap_seed`.
///
/// The candidate is the newest (highest trial id) non-holdout trial of `inputs.version`,
/// whether or not it has returns or is usable. The statistical gates use it only when it is
/// usable. The PBO matrix is the candidate's returns for its own version plus, for every other
/// version, its newest usable non-holdout trial with returns over the candidate's snapshot,
/// range and length and with the candidate's inputs; series are in ascending strategy version id.
#[must_use]
pub fn build_report(inputs: &ReportInputs) -> GateReport {
    let candidate = candidate(inputs);
    let gates = vec![
        trial_budget(inputs),
        deflated_sharpe(inputs, candidate),
        pbo_gate(inputs, candidate),
        holdout_gate(inputs),
        replay_gate(inputs.replay),
        risk_gate(inputs.risk_breaches, inputs.sent_orders),
        tracking_gate(inputs),
    ];
    GateReport {
        version: inputs.version,
        candidate_trial_id: candidate.map(|t| t.trial_id),
        gates,
        info: info(inputs, candidate),
    }
}

/// The text of [`TrackingInput::unusable`] when the newest tracking run has uncommitted changes.
const UNUSABLE_DIRTY: &str =
    "the newest tracking run was made from a build with uncommitted changes";

/// The text of [`TrackingInput::unusable`] when the newest tracking run does not have the
/// candidate's inputs or requested start date.
const UNUSABLE_INPUTS: &str = "the newest tracking run does not have the same inputs as the candidate backtest (costs, symbols, limits, starting cash, seed, start date)";

/// The text of [`TrackingInput::unusable`] when the newest tracking run does not have the symbols
/// the engine trades.
const UNUSABLE_SYMBOLS: &str =
    "the newest tracking run does not have the symbols the engine trades";

/// One engine run's equity rows and the symbols it trades. `symbols` is `None` when the run is not
/// known (hand-inserted equity, with no `live` trial).
struct Segment<'a> {
    /// The rows the comparison pairs: every equity row of the run, except the rows of its first
    /// month when the run began with a change of universe (see [`segments`]).
    rows: Vec<(NaiveDate, Decimal)>,
    /// The rows left out of `rows` by that rule.
    dropped: usize,
    symbols: Option<&'a [String]>,
}

impl Segment<'_> {
    /// The run's equity rows, the ones left out included.
    fn equity_rows(&self) -> usize {
        self.rows.len() + self.dropped
    }
}

/// A stored tracking run with its series read once, so the run is parsed once per load.
struct TrackingRun {
    series: TrialSeries,
    stored: TrialWithResult,
}

/// Loads the inputs for `version` from the store.
///
/// The equity is the `live` environment's rows if it has any, else `paper`'s. The engine's runs
/// are every `live` trial of the config in that environment, oldest first (see
/// [`trial_registry::live_runs`]). They cut the equity into segments: run `i` covers the rows
/// dated from the UTC date of its start up to that of the next run's start (the last run has no
/// upper bound). Rows before the first run belong to no segment and are left out. When there is no
/// run at all (hand-inserted equity), every row is one segment and the engine's symbols are unknown.
///
/// The current segment is the last run's. Its tracking input is built as follows. The tracking run
/// is the newest usable one for it, in `runs` order (newest first): from a clean build, with the
/// candidate's inputs (see [`same_inputs`]) and exactly the segment's symbols. A newer run that is
/// not usable does not replace an older usable one. The input pairs the current segment's equity
/// with that run by [`pair_tracking`].
///
/// A failure is remembered across runs (see [`TrackingInput::earlier_failures`]). Every earlier
/// segment is paired with each tracking run that is usable for its own symbols. The other usable
/// runs of the current segment are paired with it too. Out-of-band stretches of these are kept, with
/// repeats removed.
///
/// The input is `None` when there is no tracking run, when no segment has two equity rows, or when
/// the current segment has fewer than two and no earlier stretch is out of band. A usable run whose
/// result is incomplete or malformed gives `unreadable: true`. The candidate is found from the
/// trials already loaded, not queried again.
pub async fn load_inputs<C: GenericClient>(
    client: &C,
    version: StrategyVersionId,
    gates: Gates,
) -> Result<ReportInputs, EvalError> {
    let selection = trial_registry::selection_count(client).await?;
    let lifetime = trial_registry::lifetime_count(client).await?;
    let holdouts = trial_registry::holdout_count(client).await?;
    let trials: Vec<TrialSeries> = scoring::backtest_results(client)
        .await?
        .iter()
        .map(TrialSeries::from_stored)
        .collect();
    let (failed, scored) = scoring::replay_failures(client, version).await?;
    let breaches = scoring::risk_breaches(client, version, GATE_RULES).await?;
    let sent = scoring::sent_orders(client, version).await?;
    let (environment, equity) = account_equity::preferred(client, version).await?;
    let engine_runs = trial_registry::live_runs(client, version, Some(environment)).await?;
    let pieces = segments(&engine_runs, &equity)?;
    let runs: Vec<TrackingRun> = scoring::tracking_results(client, version)
        .await?
        .into_iter()
        .map(|stored| TrackingRun {
            series: TrialSeries::from_stored(&stored),
            stored,
        })
        .collect();
    let live = tracking_input(
        &runs,
        environment,
        &pieces,
        newest_candidate(&trials, version),
        &gates,
    );
    Ok(ReportInputs {
        version,
        gates,
        selection_trials: count(selection)?,
        lifetime_trials: count(lifetime)?,
        holdout_looks: count(holdouts)?,
        trials,
        replay: (count(failed)?, count(scored)?),
        risk_breaches: count(breaches)?,
        sent_orders: count(sent)?,
        live,
    })
}

/// The UTC date of an engine time.
fn utc_date(ts: UnixNanos) -> Result<NaiveDate, EvalError> {
    i64::try_from(ts.as_u64())
        .ok()
        .map(DateTime::<Utc>::from_timestamp_nanos)
        .map(|time| time.date_naive())
        .ok_or_else(|| EvalError::Store(StoreError::Data(format!("time {ts} out of range"))))
}

/// The engine runs' segments of `equity` (see [`load_inputs`]), oldest run first. `runs` are the
/// `live` trials of the config, oldest first. Each segment's rows are ascending by date, as `equity`
/// is. Fails only when a run's start is out of range.
///
/// Only the first run is compared from its first session: it starts in cash and [`pair_tracking`]
/// skips the leading sessions. Every later run began with a change of universe, and nothing forces
/// a rebalance then, so its first month is not compared: its rows dated in the month of its first
/// row are left out (counted in `dropped`), and the rest are what is paired.
fn segments<'a>(
    runs: &'a [trial_registry::LiveRun],
    equity: &[(NaiveDate, Decimal)],
) -> Result<Vec<Segment<'a>>, EvalError> {
    if runs.is_empty() {
        return Ok(vec![Segment {
            rows: equity.to_vec(),
            dropped: 0,
            symbols: None,
        }]);
    }
    let starts = runs
        .iter()
        .map(|run| utc_date(run.start))
        .collect::<Result<Vec<NaiveDate>, EvalError>>()?;
    let ends = starts
        .iter()
        .skip(1)
        .copied()
        .map(Some)
        .chain(std::iter::once(None));
    Ok(runs
        .iter()
        .zip(starts.iter().copied())
        .zip(ends)
        .enumerate()
        .map(|(index, ((run, from), until))| {
            let rows: Vec<(NaiveDate, Decimal)> = equity
                .iter()
                .filter(|(day, _)| *day >= from && until.is_none_or(|end| *day < end))
                .copied()
                .collect();
            let (dropped, rows) = if index == 0 {
                (0, rows)
            } else {
                leave_out_first_month(rows)
            };
            Segment {
                rows,
                dropped,
                symbols: Some(run.symbols.as_slice()),
            }
        })
        .collect())
}

/// The rows of a run that began with a change of universe, without the rows dated in the month of
/// its first row (the rows are ascending, so these lead), and how many were left out (see
/// [`segments`]).
///
/// When that month holds a single row, the following month is left out too. The run may then
/// have been registered on the month's last session after that session's rebalance had already
/// been done on the old universe, in which case the engine holds the old positions for the whole
/// of the next month. One row cannot tell that case from a change made earlier that day, so the
/// later start is taken. The month left out is never judged, so a divergence confined to it is
/// not seen: a known limit.
fn leave_out_first_month(rows: Vec<(NaiveDate, Decimal)>) -> (usize, Vec<(NaiveDate, Decimal)>) {
    let month_of = |day: NaiveDate| (day.year(), day.month());
    let in_month = |from: usize| {
        let month = rows.get(from).map(|row| month_of(row.0));
        rows.iter()
            .skip(from)
            .take_while(|(day, _)| Some(month_of(*day)) == month)
            .count()
    };
    let first_month = in_month(0);
    let dropped = if first_month == 1 {
        first_month + in_month(first_month)
    } else {
        first_month
    };
    (dropped, rows.into_iter().skip(dropped).collect())
}

/// The tracking input of the current segment (the last of `segments`) against `runs` (newest
/// first). `None` when there is no tracking run, when no segment has two equity rows (left-out
/// rows count), or when the current segment has fewer than two and no earlier segment has a
/// stretch out of band. `candidate` is the version's candidate trial, if any. The earlier
/// segments' and the other runs' remembered failures go in [`TrackingInput::earlier_failures`].
fn tracking_input(
    runs: &[TrackingRun],
    environment: &'static str,
    segments: &[Segment<'_>],
    candidate: Option<&TrialSeries>,
    gates: &Gates,
) -> Option<TrackingInput> {
    if runs.is_empty() || segments.iter().all(|segment| segment.equity_rows() < 2) {
        return None;
    }
    let (current, earlier) = segments.split_last()?;
    let remembered = remembered_failures(runs, earlier, current, candidate, gates);
    match own_input(runs, environment, current, candidate) {
        Some(input) => Some(TrackingInput {
            earlier_failures: remembered,
            ..input
        }),
        None if remembered.is_empty() => None,
        None => Some(TrackingInput {
            environment,
            stretches: Vec::new(),
            gaps: Vec::new(),
            leading_skipped: 0,
            lag_sessions: 0,
            unusable: None,
            unreadable: false,
            earlier_failures: remembered,
        }),
    }
}

/// The tracking input of the current segment's own newest usable run (see [`tracking_input`]).
/// `None` when the segment has fewer than two equity rows (left-out rows count). When no run is
/// usable the input has nothing paired and carries the newest run's reason.
fn own_input(
    runs: &[TrackingRun],
    environment: &'static str,
    current: &Segment<'_>,
    candidate: Option<&TrialSeries>,
) -> Option<TrackingInput> {
    if current.equity_rows() < 2 {
        return None;
    }
    let Some(chosen) = runs.iter().find(|run| usable_on(run, current, candidate)) else {
        let newest_reason = runs
            .first()
            .and_then(|run| unusable_reason(&run.series, candidate, current.symbols));
        return Some(TrackingInput {
            environment,
            stretches: Vec::new(),
            gaps: Vec::new(),
            leading_skipped: 0,
            lag_sessions: 0,
            unusable: newest_reason,
            unreadable: false,
            earlier_failures: Vec::new(),
        });
    };
    Some(paired_input(&chosen.stored, environment, current))
}

/// The failures remembered for the current segment (see [`load_inputs`]): the out-of-band stretches
/// of each earlier segment against the runs usable for its symbols, then those of the other usable
/// runs of the current segment (all but the newest usable one, which [`own_input`] judges), oldest
/// run first. Repeats are left out.
fn remembered_failures(
    runs: &[TrackingRun],
    earlier: &[Segment<'_>],
    current: &Segment<'_>,
    candidate: Option<&TrialSeries>,
    gates: &Gates,
) -> Vec<TrackingFailure> {
    let from_earlier = earlier
        .iter()
        .flat_map(|segment| segment_failures(runs, segment, candidate, gates));
    // Usable runs, newest first: the first is the one `own_input` judges.
    let others: Vec<&TrackingRun> = runs
        .iter()
        .filter(|run| usable_on(run, current, candidate))
        .skip(1)
        .collect();
    let from_current = others
        .iter()
        .rev()
        .flat_map(|run| failures_of(&run.stored, &current.rows, gates));
    without_repeats(from_earlier.chain(from_current).collect())
}

/// The out-of-band stretches of `segment`, against each tracking run usable for its symbols,
/// oldest run first.
fn segment_failures(
    runs: &[TrackingRun],
    segment: &Segment<'_>,
    candidate: Option<&TrialSeries>,
    gates: &Gates,
) -> Vec<TrackingFailure> {
    runs.iter()
        .rev()
        .filter(|run| usable_on(run, segment, candidate))
        .flat_map(|run| failures_of(&run.stored, &segment.rows, gates))
        .collect()
}

/// Whether `run` is usable for `segment`: clean, with the candidate's inputs and the segment's
/// symbols (see [`unusable_reason`]).
fn usable_on(run: &TrackingRun, segment: &Segment<'_>, candidate: Option<&TrialSeries>) -> bool {
    unusable_reason(&run.series, candidate, segment.symbols).is_none()
}

/// `failures` without a repeat of a stretch (the same first session, last session and sessions),
/// keeping the first of each.
fn without_repeats(failures: Vec<TrackingFailure>) -> Vec<TrackingFailure> {
    let mut seen = BTreeSet::new();
    failures
        .into_iter()
        .filter(|failure| seen.insert((failure.first, failure.last, failure.sessions)))
        .collect()
}

/// The sentence the tracking gate's note carries when the newest run could not be compared at all
/// (unreadable or unusable), or nothing when it could.
fn incomparable_text(input: &TrackingInput) -> String {
    if input.unreadable {
        "; the newest tracking run could not be computed: its result is incomplete or malformed"
            .to_owned()
    } else if let Some(why) = input.unusable {
        format!("; the newest tracking run cannot be compared: {why}")
    } else {
        String::new()
    }
}

/// The stretches of a usable tracking run, paired with `equity` as [`paired_input`] pairs them,
/// that are out of band (see [`out_of_band`]), oldest first. Only stretches of at least
/// [`MIN_TRACKING_SESSIONS`] pairs are judged. A run that cannot be read or paired gives nothing.
fn failures_of(
    run: &TrialWithResult,
    equity: &[(NaiveDate, Decimal)],
    gates: &Gates,
) -> Vec<TrackingFailure> {
    let Some((dates, returns)) = tracking_series(&run.result) else {
        return Vec::new();
    };
    let Some(pairing) = pair_tracking(equity, &dates, &returns) else {
        return Vec::new();
    };
    pairing
        .stretches
        .iter()
        .filter_map(|stretch| {
            let t = judge_stretch(stretch, gates.periods_per_year)??;
            out_of_band(&t, gates).then_some(TrackingFailure {
                first: stretch.first,
                last: stretch.last,
                sessions: stretch.live.len(),
                tracking_error: t.tracking_error,
                max_gap: t.max_gap,
            })
        })
        .collect()
}

/// Why a tracking run cannot be used, or `None` when it can: it was made from a build with no
/// uncommitted changes, it has the candidate's inputs (see [`same_inputs`]) and the candidate's
/// requested start date and, when the engine's symbols are known, exactly those symbols as a set.
fn unusable_reason(
    run: &TrialSeries,
    candidate: Option<&TrialSeries>,
    engine_symbols: Option<&[String]>,
) -> Option<&'static str> {
    if run.dirty_build != Some(false) {
        return Some(UNUSABLE_DIRTY);
    }
    // A start of 0 is what a result without the field reads as: a missing value is never equal.
    let same_start =
        |c: &TrialSeries| c.requested_start != 0 && c.requested_start == run.requested_start;
    if !candidate.is_some_and(|c| same_inputs(c, run) && same_start(c)) {
        return Some(UNUSABLE_INPUTS);
    }
    let symbols = engine_symbols?;
    let engine: BTreeSet<&str> = symbols.iter().map(String::as_str).collect();
    (symbol_set(&run.symbols) != Some(engine)).then_some(UNUSABLE_SYMBOLS)
}

/// The tracking input of a usable tracking run: the segment's rows paired by [`pair_tracking`]. The
/// rows left out by [`segments`] count in `leading_skipped`. Fewer than two rows to pair pair
/// nothing and name no gap.
fn paired_input(
    run: &TrialWithResult,
    environment: &'static str,
    segment: &Segment<'_>,
) -> TrackingInput {
    let rows = segment.rows.as_slice();
    let parsed = tracking_series(&run.result);
    // Every equity row is newer than a run with no session at all.
    let lag_sessions = match parsed.as_ref().and_then(|(dates, _)| dates.last()) {
        Some(last) => rows.iter().filter(|(day, _)| day > last).count(),
        None => rows.len(),
    };
    let (stretches, gaps, leading_skipped, unreadable) = match parsed {
        None => (Vec::new(), Vec::new(), 0, true),
        Some((dates, returns)) => match pair_tracking(rows, &dates, &returns) {
            Some(pairing) => (
                pairing.stretches,
                pairing.gaps,
                pairing.leading_skipped,
                pairing.malformed,
            ),
            None => (Vec::new(), Vec::new(), 0, false),
        },
    };
    TrackingInput {
        environment,
        stretches,
        gaps,
        leading_skipped: segment.dropped + leading_skipped,
        lag_sessions,
        unusable: None,
        unreadable,
        earlier_failures: Vec::new(),
    }
}

/// The tracking run's session dates and returns, when its result is complete, every return is a
/// number and every date is `%Y-%m-%d`. Otherwise `None`.
fn tracking_series(result: &Value) -> Option<(Vec<NaiveDate>, Vec<f64>)> {
    let returns = parse_returns(result)?;
    let dates = result
        .get("session_dates")?
        .as_array()?
        .iter()
        .map(|day| {
            day.as_str()
                .and_then(|text| NaiveDate::parse_from_str(text, "%Y-%m-%d").ok())
        })
        .collect::<Option<Vec<NaiveDate>>>()?;
    Some((dates, returns))
}

/// The gap-free stretches of paired returns of a tracking run and the equity series, as
/// [`pair_tracking`] gives them.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackingPairing {
    /// The gap-free runs of paired sessions, oldest first. Empty when nothing could be paired.
    pub stretches: Vec<TrackingStretch>,
    /// The sessions that could not be paired, ascending.
    pub gaps: Vec<NaiveDate>,
    /// Equity rows skipped before the engine first traded: after the first equity row, the rows
    /// up to and including the first change in equity (see [`pair_tracking`]).
    pub leading_skipped: usize,
    /// The inputs are malformed (see [`pair_tracking`]); the stretches and gaps are then empty.
    pub malformed: bool,
}

/// The pairing under way: the stretches so far, and whether the newest one still takes pairs. A
/// gap closes it, so the next pair starts a new stretch.
struct Walk {
    out: TrackingPairing,
    open: bool,
}

impl Walk {
    fn new(leading_skipped: usize) -> Self {
        Self {
            out: TrackingPairing {
                stretches: Vec::new(),
                gaps: Vec::new(),
                leading_skipped,
                malformed: false,
            },
            open: false,
        }
    }

    /// A session that could not be paired: it closes the open stretch. Gaps stay ascending and
    /// a session named twice is recorded once.
    fn gap(&mut self, day: NaiveDate) {
        self.open = false;
        if self.out.gaps.last() != Some(&day) {
            self.out.gaps.push(day);
        }
    }

    /// A paired session: it extends the open stretch, or starts a new one.
    fn pair(&mut self, day: NaiveDate, live: f64, backtest: f64) {
        match self.out.stretches.last_mut() {
            Some(stretch) if self.open => {
                stretch.last = day;
                stretch.live.push(live);
                stretch.backtest.push(backtest);
            }
            _ => {
                self.out.stretches.push(TrackingStretch {
                    first: day,
                    last: day,
                    live: vec![live],
                    backtest: vec![backtest],
                });
                self.open = true;
            }
        }
    }
}

/// A pairing with nothing paired and nothing named.
fn empty_pairing(leading_skipped: usize, malformed: bool) -> TrackingPairing {
    TrackingPairing {
        stretches: Vec::new(),
        gaps: Vec::new(),
        leading_skipped,
        malformed,
    }
}

/// Lines the engine's daily returns up with a tracking run's, session by session.
///
/// `equity` is the account's equity per session, ascending by date. The live return of a session
/// is `equity / previous equity row's equity - 1`. `dates` and `returns` are the tracking run's
/// (one date per return, ascending). The comparison covers the sessions up to the earlier of the
/// last equity row and the last tracking date.
///
/// Before the engine first traded there is nothing to compare. The first equity row is the start.
/// Each later row whose equity equals the row before it is a leading unchanged session. The first
/// row whose equity differs from the row before it is the first change (positions were being
/// built that day). The leading unchanged rows and the first change are skipped: they are not
/// paired and not gaps, and `leading_skipped` counts them. Pairing starts with the row after the
/// first change, whose previous row is the first change. A tracking session on or before the first
/// change is not a gap either. If the equity never changes nothing is paired.
///
/// A session pairs when its equity row and its tracking date are the same session, the tracking
/// run's session before it is the previous equity row, and the previous equity is positive with a
/// finite return. A session that cannot be paired is a gap: its date is recorded in `gaps`, and it
/// ends the open stretch. The next pair starts a new stretch. A stretch is kept when it has at
/// least one pair. Gaps are: a tracking session the equity lacks (recorded as that session, every
/// one of them), an equity row the tracking run lacks, a previous equity row the tracking run lacks
/// (recorded as that row's session), and a previous equity that is not positive or a return that is
/// not finite (recorded as the row's session). The first pair after the first change is the one
/// exception: when its tracking session does not follow the first change, the row itself is
/// recorded, since the first change is not a gap.
///
/// Returns `None` only when there are fewer than two equity rows. Malformed input (`dates` and
/// `returns` differ in length, `dates` not strictly ascending, equity not strictly ascending by
/// date) gives no stretches with `malformed` set. No tracking date at all gives no stretches and no
/// gap.
#[must_use]
pub fn pair_tracking(
    equity: &[(NaiveDate, Decimal)],
    dates: &[NaiveDate],
    returns: &[f64],
) -> Option<TrackingPairing> {
    if equity.len() < 2 {
        return None;
    }
    if dates.len() != returns.len()
        || dates.windows(2).any(|w| w[0] >= w[1])
        || equity.windows(2).any(|w| w[0].0 >= w[1].0)
    {
        return Some(empty_pairing(0, true));
    }
    // The first row whose equity differs from the row before it. Rows up to and including it
    // are skipped.
    let Some(first) = equity
        .windows(2)
        .position(|w| matches!(w, [a, b] if a.1 != b.1))
        .map(|i| i + 1)
    else {
        return Some(empty_pairing(equity.len() - 1, false));
    };
    let Some(&first_row) = equity.get(first) else {
        return Some(empty_pairing(first, false));
    };
    let Some(&last_tracked) = dates.last() else {
        return Some(empty_pairing(first, false));
    };
    let Some(&(last_equity, _)) = equity.last() else {
        return Some(empty_pairing(first, false));
    };
    let end = last_equity.min(last_tracked);
    let mut walk = Walk::new(first);
    let mut previous = first_row;
    for (index, &(day, today)) in equity.iter().enumerate().skip(first + 1) {
        if day > end {
            break;
        }
        let (previous_day, previous_equity) = previous;
        // The tracking sessions on or before the previous equity row, and those before `day`.
        let known = dates.partition_point(|tracked| *tracked <= previous_day);
        let before = dates.partition_point(|tracked| *tracked < day);
        let first_pairing = index == first + 1;
        if known < before {
            // Tracking sessions between the two equity rows: the equity series lacks them.
            if let Some(missing) = dates.get(known..before) {
                for &session in missing {
                    walk.gap(session);
                }
            }
        } else if dates.get(before) != Some(&day) {
            // An equity row the tracking run lacks.
            walk.gap(day);
        } else {
            // The tracking session before `day` must be the previous equity row, or the two
            // returns span different sessions. Before the first equity row of the span there
            // may be none (a run that starts later).
            let predecessor_ok = match before.checked_sub(1).and_then(|i| dates.get(i)) {
                Some(&tracked) => tracked == previous_day,
                None => first_pairing,
            };
            if !predecessor_ok {
                walk.gap(if first_pairing { day } else { previous_day });
            } else if let (Some(live), Some(&backtest)) =
                (live_return(today, previous_equity), returns.get(before))
            {
                walk.pair(day, live, backtest);
            } else {
                walk.gap(day);
            }
        }
        previous = (day, today);
    }
    // Tracking sessions after the last equity row walked, up to `end`, have no equity row.
    let (last_day, _) = previous;
    let upto = dates.partition_point(|tracked| *tracked <= end);
    let from = dates.partition_point(|tracked| *tracked <= last_day);
    if let Some(missing) = dates.get(from..upto) {
        for &session in missing {
            walk.gap(session);
        }
    }
    Some(walk.out)
}

/// The return of `equity` over `previous`, in `Decimal` and converted to `f64` last. `None` when
/// `previous` is not positive, or the result is not finite.
fn live_return(equity: Decimal, previous: Decimal) -> Option<f64> {
    if previous <= Decimal::ZERO {
        return None;
    }
    let ratio = equity.checked_div(previous)?.checked_sub(Decimal::ONE)?;
    ratio.to_f64().filter(|r| r.is_finite())
}

/// A database count, which can never be negative: a negative one is a data error.
fn count(value: i64) -> Result<u64, EvalError> {
    u64::try_from(value)
        .map_err(|_| EvalError::Store(StoreError::Data(format!("negative count {value}"))))
}

/// Writes the report as `eval_score` rows in one statement: `gate_<name>_status` (1 pass,
/// 0 fail, -1 not evaluated) for every gate, and `gate_<name>` for every gate with a value.
pub async fn store_report<C: GenericClient>(
    client: &C,
    report: &GateReport,
    now: UnixNanos,
) -> Result<(), EvalError> {
    let subject = report.version.0;
    let mut rows = Vec::with_capacity(report.gates.len() * 2);
    let row = |metric: String, value: f64| EvalScore {
        subject_id: subject,
        subject_type: SubjectType::StrategyVersion,
        metric,
        value,
        eval_version: EVAL_VERSION.to_owned(),
        ts: now,
    };
    for gate in &report.gates {
        rows.push(row(
            format!("gate_{}_status", gate.name),
            gate.status.score(),
        ));
        if let Some(value) = gate.value.filter(|v| v.is_finite()) {
            rows.push(row(format!("gate_{}", gate.name), value));
        }
    }
    eval_score::insert_many(client, &rows).await?;
    Ok(())
}

/// The newest non-holdout trial of the version, whether or not it has returns or is usable.
fn candidate(inputs: &ReportInputs) -> Option<&TrialSeries> {
    newest_candidate(&inputs.trials, inputs.version)
}

/// The newest non-holdout trial of `version` in `trials` (see [`candidate`]).
fn newest_candidate(trials: &[TrialSeries], version: StrategyVersionId) -> Option<&TrialSeries> {
    trials
        .iter()
        .filter(|t| t.strategy_version_id == version && !t.holdout)
        .max_by_key(|t| t.trial_id)
}

/// Whether two runs were made with the same inputs: both have a cost model and a symbol list,
/// the cost objects have the same keys and numerically equal decimal values (`"2"` and `"2.0"`
/// are equal; a value that is not a decimal string is not), and the symbol arrays hold the same
/// set of strings (order and duplicates ignored; a non-string element is not). The result also
/// depends on the risk limits, the starting cash and the seed, so those must be recorded and
/// equal on both sides; a missing value is never equal. The requested start date is compared
/// by the tracking gate, next to this (see [`unusable_reason`]).
fn same_inputs(a: &TrialSeries, b: &TrialSeries) -> bool {
    same_costs(&a.costs, &b.costs)
        && same_symbols(&a.symbols, &b.symbols)
        && same_present(&a.limits_hash, &b.limits_hash)
        && same_starting_cash(a.starting_cash.as_deref(), b.starting_cash.as_deref())
        && same_present(&a.seed, &b.seed)
}

/// Both present and equal.
fn same_present<T: PartialEq>(a: &Option<T>, b: &Option<T>) -> bool {
    matches!((a, b), (Some(x), Some(y)) if x == y)
}

/// Both decimal strings and numerically equal (`"100000"` and `"100000.0"`); a value that is not
/// a decimal is not equal to anything.
fn same_starting_cash(a: Option<&str>, b: Option<&str>) -> bool {
    let parse = |text: Option<&str>| text.and_then(|s| Decimal::from_str(s).ok());
    matches!((parse(a), parse(b)), (Some(x), Some(y)) if x == y)
}

fn same_costs(a: &Value, b: &Value) -> bool {
    let (Some(a), Some(b)) = (a.as_object(), b.as_object()) else {
        return false;
    };
    a.len() == b.len()
        && a.iter()
            .all(|(key, value)| b.get(key).is_some_and(|other| same_decimal(value, other)))
}

/// Two JSON values that are decimal strings and numerically equal.
fn same_decimal(a: &Value, b: &Value) -> bool {
    let parse = |value: &Value| value.as_str().and_then(|s| Decimal::from_str(s).ok());
    matches!((parse(a), parse(b)), (Some(x), Some(y)) if x == y)
}

fn same_symbols(a: &Value, b: &Value) -> bool {
    matches!((symbol_set(a), symbol_set(b)), (Some(x), Some(y)) if x == y)
}

/// The set of symbols of a symbol array, or `None` when it is not an array of strings.
fn symbol_set(value: &Value) -> Option<BTreeSet<&str>> {
    value.as_array()?.iter().map(Value::as_str).collect()
}

/// The holdout run judged by the gate: the version's oldest holdout run, whatever its inputs.
/// The first look counts; no later look, re-run or change of costs can replace it.
fn judged_holdout_run(inputs: &ReportInputs) -> Option<&TrialSeries> {
    inputs
        .trials
        .iter()
        .filter(|t| t.holdout && t.strategy_version_id == inputs.version)
        .min_by_key(|t| t.trial_id)
}

/// The holdout baseline of `run`: the newest usable ordinary run of the version registered before
/// `run`, with the same inputs as `run`, the same bar file and the same requested start, and whose
/// returns are a strict prefix of the returns of `run` (see [`extends_returns`]). With the same
/// inputs and the same bars before the boundary a deterministic engine gives the same returns
/// session for session, so a prefix mismatch means the bars or an unrecorded input differed. It
/// depends only on what existed when the look was made, so nothing registered later can change it.
fn holdout_baseline<'a>(inputs: &'a ReportInputs, run: &TrialSeries) -> Option<&'a TrialSeries> {
    inputs
        .trials
        .iter()
        .filter(|t| {
            !t.holdout
                && t.strategy_version_id == inputs.version
                && t.trial_id < run.trial_id
                && t.usable(&inputs.gates).is_ok()
                && same_inputs(t, run)
                && same_present(&t.bars_file, &run.bars_file)
                && t.requested_start == run.requested_start
                && extends_returns(run, t)
        })
        .max_by_key(|t| t.trial_id)
}

/// Whether the returns of `base` are a strict prefix of the returns of `run`: both are present,
/// `run` has more, and the first `base.len()` elements are equal. Exact equality, since both series
/// were rounded the same way by the job.
fn extends_returns(run: &TrialSeries, base: &TrialSeries) -> bool {
    match (base.returns.as_deref(), run.returns.as_deref()) {
        (Some(b), Some(r)) => r.len() > b.len() && r.get(..b.len()) == Some(b),
        _ => false,
    }
}

/// Whether the returns of `a` and `b` are both present and equal, element for element.
fn same_returns(a: &TrialSeries, b: &TrialSeries) -> bool {
    matches!(
        (a.returns.as_deref(), b.returns.as_deref()),
        (Some(x), Some(y)) if x == y
    )
}

/// Whether two runs cover the same experiment: the same non-empty data snapshot and requested
/// range, with the same inputs (see [`same_inputs`]).
fn same_experiment(a: &TrialSeries, b: &TrialSeries) -> bool {
    !a.data_snapshot_id.is_empty()
        && a.data_snapshot_id == b.data_snapshot_id
        && a.requested_start == b.requested_start
        && a.requested_end == b.requested_end
        && same_inputs(a, b)
}

/// The annualised Sharpe of a run's returns from the first non-zero return on, or `None` when
/// it has no returns or none is defined.
fn baseline_active_sharpe(trial: &TrialSeries, periods_per_year: u32) -> Option<f64> {
    trial
        .returns
        .as_deref()
        .and_then(|returns| moments::sharpe(active_returns(returns)))
        .map(|s| moments::annualise(s, periods_per_year))
}

/// The number of holdout trials the version has, whatever their costs.
fn holdout_runs_for_version(inputs: &ReportInputs) -> usize {
    inputs
        .trials
        .iter()
        .filter(|t| t.holdout && t.strategy_version_id == inputs.version)
        .count()
}

/// A run's returns from its first non-zero return on. The flat warm-up before the first
/// trade would understate its Sharpe ratio.
fn active_returns(returns: &[f64]) -> &[f64] {
    let start = returns
        .iter()
        .position(|r| *r != 0.0)
        .unwrap_or(returns.len());
    returns.get(start..).unwrap_or_default()
}

/// A verdict with a value, judged by `pass`.
fn judged(
    name: &'static str,
    pass: bool,
    value: Option<f64>,
    threshold: Option<f64>,
    note: String,
) -> GateResult {
    GateResult {
        name,
        status: if pass {
            GateStatus::Pass
        } else {
            GateStatus::Fail
        },
        value,
        threshold,
        note,
    }
}

fn undecided(
    name: &'static str,
    value: Option<f64>,
    threshold: Option<f64>,
    note: &str,
) -> GateResult {
    GateResult {
        name,
        status: GateStatus::NotEvaluated,
        value,
        threshold,
        note: note.to_owned(),
    }
}

/// A statistical gate's note when its candidate trial cannot be used.
fn cannot_use(reason: &str) -> String {
    format!("the candidate trial cannot be used: {reason}")
}

/// The candidate's returns, when the candidate is usable; otherwise the note saying why not.
fn usable_returns<'a>(candidate: &'a TrialSeries, gates: &Gates) -> Result<&'a [f64], String> {
    candidate.usable(gates).map_err(cannot_use)?;
    candidate
        .returns
        .as_deref()
        .ok_or_else(|| cannot_use("no complete return series"))
}

/// The last `holdout_sessions` returns of a holdout run. An error (the note) when the run has no
/// returns, no recorded session count or fewer than [`MIN_HOLDOUT_SESSIONS`], or more sessions
/// than returns.
fn holdout_tail(run: &TrialSeries) -> Result<&[f64], String> {
    let too_few = || format!("fewer than {MIN_HOLDOUT_SESSIONS} holdout sessions");
    let returns = run.returns.as_deref().ok_or_else(too_few)?;
    let sessions = run
        .holdout_sessions
        .filter(|sessions| *sessions >= MIN_HOLDOUT_SESSIONS)
        .ok_or_else(too_few)?;
    let sessions = usize::try_from(sessions).map_err(|_| too_few())?;
    returns
        .len()
        .checked_sub(sessions)
        .and_then(|start| returns.get(start..))
        .ok_or_else(|| "more holdout sessions than the holdout run has returns".to_owned())
}

/// The trial budget: the selecting trials (see [`ReportInputs::selection_trials`]) against the
/// budget. The note also gives every registered trial, which is reported and not judged.
fn trial_budget(inputs: &ReportInputs) -> GateResult {
    let value = inputs.selection_trials as f64;
    let threshold = f64::from(inputs.gates.trial_budget);
    judged(
        "trial_budget",
        value <= threshold,
        Some(value),
        Some(threshold),
        format!(
            "{} selecting trials against a budget of {} ({} registered in all)",
            inputs.selection_trials, inputs.gates.trial_budget, inputs.lifetime_trials
        ),
    )
}

fn deflated_sharpe(inputs: &ReportInputs, candidate: Option<&TrialSeries>) -> GateResult {
    const NAME: &str = "deflated_sharpe";
    let threshold = Some(inputs.gates.deflated_sharpe_min);
    let Some(candidate) = candidate else {
        return undecided(
            NAME,
            None,
            threshold,
            "no backtest trial of this version has a stored result yet",
        );
    };
    let returns = match usable_returns(candidate, &inputs.gates) {
        Ok(returns) => returns,
        Err(note) => return undecided(NAME, None, threshold, &note),
    };

    // One Sharpe per experiment (see `same_experiment`) from usable ordinary runs: the newest of
    // each. Newest first, a run is kept unless a kept run of its version is the same experiment
    // or has exactly the same returns. The second test matters: a re-run that changes only an
    // input the strategy ignores (the seed, for one) is the same result again, and counting it
    // as a new trial Sharpe would shrink their variance and so flatter the deflated Sharpe.
    let mut usable: Vec<&TrialSeries> = inputs
        .trials
        .iter()
        .filter(|t| !t.holdout && t.usable(&inputs.gates).is_ok())
        .collect();
    usable.sort_by_key(|t| Reverse(t.trial_id));
    let mut kept: Vec<&TrialSeries> = Vec::new();
    let mut sharpes: Vec<f64> = Vec::new();
    for trial in usable {
        let Some(sharpe) = trial.returns.as_deref().and_then(moments::sharpe) else {
            continue;
        };
        let repeat = kept.iter().any(|k| {
            k.strategy_version_id == trial.strategy_version_id
                && (same_experiment(k, trial) || same_returns(k, trial))
        });
        if !repeat {
            kept.push(trial);
            sharpes.push(sharpe);
        }
    }
    // Oldest first, as the trials were registered.
    sharpes.reverse();

    // The selecting trials (see `ReportInputs::selection_trials`) are the trials this gate counts.
    let selection = inputs.selection_trials;
    if selection >= 2 {
        let usable = u64::try_from(sharpes.len()).unwrap_or(u64::MAX);
        if usable.saturating_mul(2) < selection {
            return undecided(
                NAME,
                None,
                threshold,
                &format!(
                    "fewer than half the selecting trials have a usable Sharpe: {usable} of {selection}"
                ),
            );
        }
        if moments::variance(&sharpes).is_none_or(|v| v <= 0.0) {
            return undecided(
                NAME,
                None,
                threshold,
                "the trial Sharpes do not vary, so there is nothing to deflate with",
            );
        }
    }

    let minimum = inputs.gates.deflated_sharpe_min;
    match dsr::deflated_sharpe(returns, &sharpes, selection) {
        None => undecided(
            NAME,
            None,
            threshold,
            "could not be computed: too few returns, zero variance, or fewer than two trial \
             Sharpes for more than one trial",
        ),
        Some(value) => judged(
            NAME,
            value >= minimum,
            Some(value),
            threshold,
            format!("deflated Sharpe {value:.4} against a minimum of {minimum}"),
        ),
    }
}

/// The candidate's returns (for its own version) and, for every other version, its newest
/// usable non-holdout trial with returns over the same snapshot, range and length and with the
/// candidate's inputs (see [`same_inputs`]), in ascending strategy version id.
fn pbo_matrix<'a>(
    inputs: &'a ReportInputs,
    candidate: &TrialSeries,
    returns: &[f64],
) -> Vec<&'a [f64]> {
    let mut newest: BTreeMap<StrategyVersionId, (i64, &'a [f64])> = BTreeMap::new();
    for trial in &inputs.trials {
        if trial.holdout || trial.usable(&inputs.gates).is_err() {
            continue;
        }
        let Some(series) = trial.returns.as_deref() else {
            continue;
        };
        let same_data = trial.data_snapshot_id == candidate.data_snapshot_id
            && trial.requested_start == candidate.requested_start
            && trial.requested_end == candidate.requested_end
            && series.len() == returns.len();
        // The candidate stands for its own version; another version enters only with the same inputs.
        let own_version = trial.strategy_version_id == candidate.strategy_version_id;
        if !same_data || !(own_version || same_inputs(trial, candidate)) {
            continue;
        }
        let entry = newest
            .entry(trial.strategy_version_id)
            .or_insert((trial.trial_id, series));
        if trial.trial_id > entry.0 {
            *entry = (trial.trial_id, series);
        }
    }
    newest.into_values().map(|(_, series)| series).collect()
}

fn pbo_gate(inputs: &ReportInputs, candidate: Option<&TrialSeries>) -> GateResult {
    const NAME: &str = "pbo";
    let threshold = Some(inputs.gates.pbo_max);
    let Some(candidate) = candidate else {
        return undecided(
            NAME,
            None,
            threshold,
            "no backtest trial of this version has a stored result yet",
        );
    };
    let returns = match usable_returns(candidate, &inputs.gates) {
        Ok(returns) => returns,
        Err(note) => return undecided(NAME, None, threshold, &note),
    };
    let matrix = pbo_matrix(inputs, candidate, returns);
    let minimum = inputs.gates.pbo_min_configs;
    let found = matrix.len();
    if found < usize::try_from(minimum).unwrap_or(usize::MAX) {
        return undecided(
            NAME,
            None,
            threshold,
            &format!("needs at least {minimum} configurations over the same data, found {found}"),
        );
    }
    let maximum = inputs.gates.pbo_max;
    match pbo::pbo(&matrix) {
        None => undecided(
            NAME,
            None,
            threshold,
            "could not be computed: the series need at least 32 sessions and equal lengths",
        ),
        Some(value) => judged(
            NAME,
            value <= maximum,
            Some(value),
            threshold,
            format!("PBO {value:.4} against a maximum of {maximum} over {found} configurations"),
        ),
    }
}

fn holdout_gate(inputs: &ReportInputs) -> GateResult {
    const NAME: &str = "holdout";
    let gates = &inputs.gates;
    let max_looks = f64::from(gates.holdout_max_looks);
    let looks = inputs.holdout_looks as f64;
    if looks > max_looks {
        return judged(
            NAME,
            false,
            Some(looks),
            Some(max_looks),
            format!("{looks} holdout runs exceed the {max_looks} allowed; the holdout is retired"),
        );
    }
    let ppy = gates.periods_per_year;
    // (b) and (c): nothing to judge yet.
    let Some(candidate) = candidate(inputs) else {
        return undecided(
            NAME,
            None,
            None,
            "no backtest trial of this version has a stored result yet",
        );
    };
    let Some(run) = judged_holdout_run(inputs) else {
        return undecided(NAME, None, None, "no holdout run for this version yet");
    };
    // (d): the candidate must be what the holdout was looked at with.
    if !same_inputs(candidate, run) {
        return undecided(
            NAME,
            None,
            None,
            "the candidate's inputs (costs, symbols, limits, starting cash or seed) differ from those the holdout was looked at with",
        );
    }
    // (e) and (f): a run that cannot be used, or that went flat, is not judged on its Sharpe.
    if let Err(reason) = run.usable(gates) {
        return undecided(
            NAME,
            None,
            None,
            &format!("the holdout run cannot be used: {reason}"),
        );
    }
    // Before any Sharpe: a run that went flat has zero returns and no Sharpe ratio. A run whose
    // final mode is not recorded cannot be told apart from one that went flat.
    if run.final_drawdown_mode.is_none() {
        return undecided(
            NAME,
            None,
            None,
            "the holdout run's final drawdown mode is not recorded",
        );
    }
    if run.final_drawdown_mode.as_deref() == Some("flat") {
        return judged(
            NAME,
            false,
            None,
            None,
            "the holdout run ended flat after a drawdown".to_owned(),
        );
    }
    // (g): the holdout sessions.
    let tail = match holdout_tail(run) {
        Ok(tail) => tail,
        Err(note) => return undecided(NAME, None, None, &note),
    };
    // (h) and (i): the threshold comes from the baseline, which the look fixed.
    let Some(baseline) = holdout_baseline(inputs, run) else {
        return undecided(
            NAME,
            None,
            None,
            "no usable ordinary run before the first holdout look has its inputs, start date, bar file and the same returns up to its end",
        );
    };
    if !same_experiment(candidate, baseline) || !same_returns(candidate, baseline) {
        return undecided(
            NAME,
            None,
            None,
            "the holdout look tested another experiment than the candidate (the last ordinary run before the look)",
        );
    }
    // (j1): a baseline that ended flat after a drawdown has nothing to set a threshold, and one
    // whose final mode is not recorded cannot be told apart from one that did.
    if baseline.final_drawdown_mode.is_none() {
        return undecided(
            NAME,
            None,
            None,
            "the holdout baseline's final drawdown mode is not recorded",
        );
    }
    if baseline.final_drawdown_mode.as_deref() == Some("flat") {
        return undecided(
            NAME,
            None,
            None,
            "the holdout baseline ended flat after a drawdown",
        );
    }
    // (j2): a short baseline has a noisy Sharpe ratio, so it cannot set a threshold. Only
    // sessions with a non-zero return count: a run that idles through zeros is not a long run.
    let non_zero_sessions = baseline
        .returns
        .as_deref()
        .map_or(0, |returns| returns.iter().filter(|r| **r != 0.0).count());
    if non_zero_sessions < MIN_BASELINE_SESSIONS {
        return undecided(
            NAME,
            None,
            None,
            &format!(
                "the holdout baseline has fewer than {MIN_BASELINE_SESSIONS} sessions with a non-zero return"
            ),
        );
    }
    // (k) and (l): a zero or negative threshold would pass anything.
    let Some(baseline_sharpe) = baseline_active_sharpe(baseline, ppy) else {
        return undecided(
            NAME,
            None,
            None,
            "the holdout baseline's active Sharpe ratio is undefined",
        );
    };
    if baseline_sharpe <= 0.0 {
        return undecided(
            NAME,
            None,
            None,
            "the holdout baseline's Sharpe is not positive, so there is nothing for the holdout to hold up",
        );
    }
    let threshold = (1.0 - gates.sharpe_haircut) * baseline_sharpe;
    // (m): the holdout sessions have a Sharpe ratio.
    let Some(value) = moments::sharpe(tail).map(|s| moments::annualise(s, ppy)) else {
        return undecided(
            NAME,
            None,
            Some(threshold),
            "the holdout sessions have no Sharpe ratio",
        );
    };
    // (n).
    judged(
        NAME,
        value >= threshold,
        Some(value),
        Some(threshold),
        format!(
            "holdout Sharpe {value:.4} over the last {} sessions against a haircut Sharpe of {threshold:.4}",
            tail.len()
        ),
    )
}

fn replay_gate((failed, scored): (u64, u64)) -> GateResult {
    const NAME: &str = "replay";
    if scored == 0 {
        return undecided(
            NAME,
            None,
            Some(0.0),
            "no decision of this version has a replay score yet",
        );
    }
    judged(
        NAME,
        failed == 0,
        Some(failed as f64),
        Some(0.0),
        format!("{failed} of {scored} scored decisions do not replay to the same decision"),
    )
}

fn risk_gate(breaches: u64, sent: u64) -> GateResult {
    const NAME: &str = "risk_breaches";
    if sent == 0 {
        return undecided(NAME, None, Some(0.0), "this version has sent no order");
    }
    judged(
        NAME,
        breaches == 0,
        Some(breaches as f64),
        Some(0.0),
        format!("{breaches} orders went beyond the intent after a failed risk check"),
    )
}

/// A stretch's sessions as `first to last`.
fn stretch_span(stretch: &TrackingStretch) -> String {
    format!("{} to {}", stretch.first, stretch.last)
}

/// Whether a tracking run's figures are outside the limits: the tracking error above
/// `tracking_error_max` or the largest gap above `tracking_gap_max`. A NaN figure is out of band,
/// as it is not within a limit.
fn out_of_band(t: &tracking::Tracking, gates: &Gates) -> bool {
    !(t.tracking_error <= gates.tracking_error_max && t.max_gap <= gates.tracking_gap_max)
}

/// Judges one stretch: `None` when it has fewer than [`MIN_TRACKING_SESSIONS`] pairs and so is
/// not judged, `Some(None)` when it is long enough but its figures cannot be computed, and
/// `Some(Some(t))` with its tracking error and largest gap.
fn judge_stretch(
    stretch: &TrackingStretch,
    periods_per_year: u32,
) -> Option<Option<tracking::Tracking>> {
    (stretch.live.len() >= MIN_TRACKING_SESSIONS)
        .then(|| tracking::tracking(&stretch.live, &stretch.backtest, periods_per_year))
}

/// The suffix of the tracking gate's notes, for every verdict that is not an unusable run or an
/// unreadable one: the leading sessions left out, the newest five gaps (and how many earlier ones),
/// and the earlier stretches too short to judge. Each part is present only when it applies.
fn left_out_text(input: &TrackingInput) -> String {
    let mut parts = Vec::new();
    if input.leading_skipped > 0 {
        parts.push(format!(
            "; {} leading sessions are left out (before the engine first traded, or before the first month end after a change of universe)",
            input.leading_skipped
        ));
    }
    if !input.gaps.is_empty() {
        let newest: Vec<String> = input
            .gaps
            .iter()
            .rev()
            .take(5)
            .rev()
            .map(ToString::to_string)
            .collect();
        let names = newest.join(", ");
        let earlier = input.gaps.len().saturating_sub(5);
        parts.push(if earlier > 0 {
            format!("; no equity and tracking pair for {names} and {earlier} earlier")
        } else {
            format!("; no equity and tracking pair for {names}")
        });
    }
    let unjudged = input.stretches.split_last().map_or(0, |(_, earlier)| {
        earlier
            .iter()
            .filter(|stretch| stretch.live.len() < MIN_TRACKING_SESSIONS)
            .count()
    });
    if unjudged == 1 {
        parts.push(format!(
            "; 1 earlier stretch of fewer than {MIN_TRACKING_SESSIONS} sessions is not judged"
        ));
    } else if unjudged > 1 {
        parts.push(format!(
            "; {unjudged} earlier stretches of fewer than {MIN_TRACKING_SESSIONS} sessions are not judged"
        ));
    }
    parts.concat()
}

/// The tracking gate's note: the newest stretch (judged, or named as under the floor), each judged
/// earlier stretch, a remark when an earlier stretch is out of band, the stretches remembered from
/// older tracking runs (see [`TrackingInput::earlier_failures`]), why the newest run could not be
/// compared when it could not (see [`incomparable_text`]), and the suffix (see [`left_out_text`]).
/// The limits are `gates`.
fn tracking_note(
    input: &TrackingInput,
    newest: Option<&TrackingStretch>,
    newest_t: Option<Option<tracking::Tracking>>,
    judged_earlier: &[(&TrackingStretch, Option<tracking::Tracking>)],
    gates: &Gates,
) -> String {
    let max_error = gates.tracking_error_max;
    let max_gap = gates.tracking_gap_max;
    let environment = input.environment;
    let sessions = newest.map_or(0, |stretch| stretch.live.len());
    let mut parts = vec![match (newest, newest_t) {
        (Some(stretch), Some(Some(t))) => format!(
            "{environment} equity, {}, {sessions} sessions: tracking error {:.4} against {max_error} and largest gap {:.4} against {max_gap}",
            stretch_span(stretch),
            t.tracking_error,
            t.max_gap
        ),
        (Some(stretch), Some(None)) => format!(
            "{environment} equity, {}, {sessions} sessions: tracking error and largest gap could not be computed",
            stretch_span(stretch)
        ),
        (Some(stretch), None) => format!(
            "{environment} equity, {}, {sessions} sessions: under the {MIN_TRACKING_SESSIONS}-session floor, not judged",
            stretch_span(stretch)
        ),
        (None, _) => format!("{environment} equity: no paired sessions"),
    }];
    parts.extend(judged_earlier.iter().map(|(stretch, t)| match t {
        Some(t) => format!(
            "; earlier stretch ({}, {} sessions: tracking error {:.4}, largest gap {:.4})",
            stretch_span(stretch),
            stretch.live.len(),
            t.tracking_error,
            t.max_gap
        ),
        None => format!(
            "; earlier stretch ({}, {} sessions: could not be computed)",
            stretch_span(stretch),
            stretch.live.len()
        ),
    }));
    if judged_earlier
        .iter()
        .any(|(_, t)| matches!(t, Some(t) if out_of_band(t, gates)))
    {
        parts.push("; an earlier stretch is out of band".to_owned());
    }
    if !input.earlier_failures.is_empty() {
        let remembered: Vec<String> = input
            .earlier_failures
            .iter()
            .map(|failure| {
                format!(
                    "({} to {}, {} sessions: tracking error {:.4}, largest gap {:.4})",
                    failure.first,
                    failure.last,
                    failure.sessions,
                    failure.tracking_error,
                    failure.max_gap
                )
            })
            .collect();
        parts.push(format!(
            "; an earlier tracking run was out of band {}",
            remembered.join(", ")
        ));
    }
    parts.push(incomparable_text(input));
    parts.push(left_out_text(input));
    parts.concat()
}

/// The largest tracking error among the judged stretches that could be computed and the remembered
/// failures, `None` when there is none.
fn worst_error(
    newest_t: Option<Option<tracking::Tracking>>,
    judged_earlier: &[(&TrackingStretch, Option<tracking::Tracking>)],
    remembered: &[TrackingFailure],
) -> Option<f64> {
    newest_t
        .flatten()
        .into_iter()
        .chain(judged_earlier.iter().filter_map(|(_, t)| *t))
        .map(|t| t.tracking_error)
        .chain(remembered.iter().map(|failure| failure.tracking_error))
        .reduce(f64::max)
}

/// The tracking gate's `fail` verdict: the worst tracking error among the judged stretches and the
/// remembered failures, and the note (see [`tracking_note`]).
fn tracking_failed(
    input: &TrackingInput,
    newest: Option<&TrackingStretch>,
    newest_t: Option<Option<tracking::Tracking>>,
    judged_earlier: &[(&TrackingStretch, Option<tracking::Tracking>)],
    gates: &Gates,
) -> GateResult {
    let worst = worst_error(newest_t, judged_earlier, &input.earlier_failures);
    let note = tracking_note(input, newest, newest_t, judged_earlier, gates);
    judged(
        "tracking",
        false,
        worst,
        Some(gates.tracking_error_max),
        note,
    )
}

/// Judges the tracking gate, in this order: no live returns; a remembered failure (see
/// [`TrackingInput::earlier_failures`]) fails the gate, whatever the newest run's state; unreadable;
/// no usable tracking run (the reason is the note); every stretch of at least
/// `MIN_TRACKING_SESSIONS` pairs is judged and any out of band fails the gate, whatever the
/// staleness or the newest stretch's length; a run more than `MAX_TRACKING_LAG_SESSIONS` equity
/// rows behind is not evaluated; a newest stretch under the floor is not evaluated; otherwise the
/// gate passes. The value is the worst tracking error among the judged stretches and the remembered
/// failures. The note names the newest stretch, each earlier judged stretch and each remembered
/// failure, and says why the newest run could not be compared when it could not.
fn tracking_gate(inputs: &ReportInputs) -> GateResult {
    const NAME: &str = "tracking";
    let gates = &inputs.gates;
    let max_error = gates.tracking_error_max;
    let Some(input) = inputs.live.as_ref() else {
        return undecided(NAME, None, Some(max_error), "no live returns yet");
    };
    let ppy = gates.periods_per_year;
    let (newest, earlier) = match input.stretches.split_last() {
        Some((newest, earlier)) => (Some(newest), earlier),
        None => (None, [].as_slice()),
    };
    let newest_t = newest.and_then(|stretch| judge_stretch(stretch, ppy));
    let judged_earlier: Vec<(&TrackingStretch, Option<tracking::Tracking>)> = earlier
        .iter()
        .filter_map(|stretch| judge_stretch(stretch, ppy).map(|t| (stretch, t)))
        .collect();
    let newest_out = matches!(newest_t, Some(Some(t)) if out_of_band(&t, gates));
    let earlier_out = judged_earlier
        .iter()
        .any(|(_, t)| matches!(t, Some(t) if out_of_band(t, gates)));
    if !input.earlier_failures.is_empty() {
        return tracking_failed(input, newest, newest_t, &judged_earlier, gates);
    }
    if input.unreadable {
        return undecided(
            NAME,
            None,
            Some(max_error),
            "could not be computed: the tracking run's result is incomplete or malformed",
        );
    }
    if let Some(why) = input.unusable {
        return undecided(
            NAME,
            None,
            Some(max_error),
            &format!("{why}; make a tracking run from a clean build with the candidate's inputs"),
        );
    }
    if newest_out || earlier_out {
        return tracking_failed(input, newest, newest_t, &judged_earlier, gates);
    }
    if input.lag_sessions > MAX_TRACKING_LAG_SESSIONS {
        return undecided(
            NAME,
            None,
            Some(max_error),
            &format!(
                "the tracking run is {} sessions older than the newest equity row; make a new tracking run{}",
                input.lag_sessions,
                left_out_text(input)
            ),
        );
    }
    if newest_t.is_none() {
        let sessions = newest.map_or(0, |stretch| stretch.live.len());
        let since = newest.map_or_else(
            || "the start".to_owned(),
            |stretch| stretch.first.to_string(),
        );
        return undecided(
            NAME,
            None,
            Some(max_error),
            &format!(
                "{sessions} paired sessions since {since}; at least {MIN_TRACKING_SESSIONS} are needed{}",
                left_out_text(input)
            ),
        );
    }
    let uncomputed =
        matches!(newest_t, Some(None)) || judged_earlier.iter().any(|(_, t)| t.is_none());
    if uncomputed {
        return undecided(
            NAME,
            None,
            Some(max_error),
            &format!(
                "could not be computed: live and backtest returns must cover the same sessions{}",
                left_out_text(input)
            ),
        );
    }
    let worst = worst_error(newest_t, &judged_earlier, &input.earlier_failures);
    let note = tracking_note(input, newest, newest_t, &judged_earlier, gates);
    judged(NAME, true, worst, Some(max_error), note)
}

/// An annualised per-period ratio as a statistic for the bootstrap.
fn annualised(
    stat: fn(&[f64]) -> Option<f64>,
    periods_per_year: u32,
) -> impl Fn(&[f64]) -> Option<f64> {
    move |returns: &[f64]| stat(returns).map(|s| moments::annualise(s, periods_per_year))
}

/// A `[lower, upper]` pair as JSON, or null.
fn pair(interval: Option<(f64, f64)>) -> Value {
    interval.map_or(Value::Null, |(lower, upper)| json!([lower, upper]))
}

/// The annualised Sharpe of each purged fold's test range, or null when the folds cannot be
/// built.
fn fold_sharpes(returns: &[f64], gates: &Gates) -> Value {
    let embargo = gates.cv_embargo_sessions as usize;
    match cv::folds(returns.len(), gates.cv_folds as usize, embargo, embargo) {
        Ok(folds) => Value::Array(
            folds
                .iter()
                .map(|fold| {
                    finite(
                        returns
                            .get(fold.test.clone())
                            .and_then(moments::sharpe)
                            .map(|s| moments::annualise(s, gates.periods_per_year)),
                    )
                })
                .collect(),
        ),
        Err(_) => Value::Null,
    }
}

/// The figures that inform but do not gate. Those computed from the candidate's returns are
/// null when there is no candidate or no returns.
fn info(inputs: &ReportInputs, candidate: Option<&TrialSeries>) -> Value {
    let gates = &inputs.gates;
    let ppy = gates.periods_per_year;
    let returns = candidate.and_then(|t| t.returns.as_deref());
    let config = BootstrapConfig::with_seed(gates.bootstrap_seed);
    let sharpe = returns
        .and_then(moments::sharpe)
        .map(|s| moments::annualise(s, ppy));
    let haircut = sharpe.map(|s| ((1.0 - gates.sharpe_haircut) * s).max(0.0));
    let active_sharpe = returns
        .map(active_returns)
        .and_then(moments::sharpe)
        .map(|s| moments::annualise(s, ppy));
    let sharpe_interval =
        returns.and_then(|r| bootstrap::interval(r, annualised(moments::sharpe, ppy), &config));
    let sortino_interval =
        returns.and_then(|r| bootstrap::interval(r, annualised(moments::sortino, ppy), &config));
    let expectancy_interval = returns.and_then(|r| bootstrap::interval(r, moments::mean, &config));
    let baseline = judged_holdout_run(inputs).and_then(|run| holdout_baseline(inputs, run));
    json!({
        "summary": candidate.map_or(Value::Null, |t| t.summary.clone()),
        "sharpe": finite(sharpe),
        "sortino": finite(
            returns
                .and_then(moments::sortino)
                .map(|s| moments::annualise(s, ppy))
        ),
        "expectancy": finite(returns.and_then(moments::mean)),
        "max_drawdown": finite(returns.and_then(moments::max_drawdown)),
        "sharpe_interval": pair(sharpe_interval),
        "sortino_interval": pair(sortino_interval),
        "expectancy_interval": pair(expectancy_interval),
        "fold_sharpes": returns.map_or(Value::Null, |r| fold_sharpes(r, gates)),
        "haircut_sharpe": finite(haircut),
        "haircut_sharpe_note": "the limits file's haircut_sharpe may not exceed this",
        "active_sharpe": finite(active_sharpe),
        "holdout_baseline_active_sharpe": finite(
            baseline.and_then(|baseline| baseline_active_sharpe(baseline, ppy))
        ),
        "lifetime_trials": inputs.lifetime_trials,
        "selection_trials": inputs.selection_trials,
        "trial_budget": gates.trial_budget,
        "candidate_trial_id": candidate.map(|t| t.trial_id),
        "candidate_run": candidate_run(inputs, candidate),
        "holdout_run": holdout_run(inputs, baseline),
    })
}

/// How the candidate was run, and whether its statistics may be used. Null without a candidate.
fn candidate_run(inputs: &ReportInputs, candidate: Option<&TrialSeries>) -> Value {
    candidate.map_or(Value::Null, |t| {
        let reason = t.usable(&inputs.gates).err();
        json!({
            "dirty_build": t.dirty_build,
            "costs": t.costs,
            "symbols": t.symbols,
            "limits_hash": t.limits_hash,
            "starting_cash": t.starting_cash,
            "seed": t.seed,
            "bars_file": t.bars_file,
            "requested_start": t.requested_start,
            "requested_end": t.requested_end,
            "data_end": t.data_end,
            "holdout_start": t.holdout_start,
            "usable": reason.is_none(),
            "not_usable_reason": reason,
        })
    })
}

/// The holdout run the holdout gate judges (the version's oldest holdout run): its annualised
/// Sharpe over the holdout sessions (the figure the gate compares), its costs, symbols, limits,
/// starting cash and seed, its holdout baseline (`baseline`, null when there is none), and how many
/// holdout runs the version has in all. Null without a holdout run of the version.
fn holdout_run(inputs: &ReportInputs, baseline: Option<&TrialSeries>) -> Value {
    let ppy = inputs.gates.periods_per_year;
    judged_holdout_run(inputs).map_or(Value::Null, |run| {
        let sharpe = holdout_tail(run)
            .ok()
            .and_then(moments::sharpe)
            .map(|s| moments::annualise(s, ppy));
        json!({
            "trial_id": run.trial_id,
            "holdout_sessions": run.holdout_sessions,
            "final_drawdown_mode": run.final_drawdown_mode,
            "sharpe": finite(sharpe),
            "costs": run.costs,
            "symbols": run.symbols,
            "limits_hash": run.limits_hash,
            "starting_cash": run.starting_cash,
            "seed": run.seed,
            "bars_file": run.bars_file,
            "baseline_trial_id": baseline.map(|t| t.trial_id),
            "holdout_runs_for_version": holdout_runs_for_version(inputs),
        })
    })
}
