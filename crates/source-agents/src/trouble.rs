//! Trouble on a sandbox that only the owner can fix (decision
//! `agents-sandbox-trouble`): Claude isn't signed in there, or a usage or
//! spend limit was reached. Every run sent there fails the same way until
//! the owner acts, so the pod says it once (a banner on the runner's
//! status and one warning) instead of once per run, holds the schedules
//! that would run there ([`crate::schedules::tick`]) and tries one of them
//! again now and then ([`PROBE_AFTER_MS`]) to see whether it was fixed.
//!
//! Read from the runner's mirror alone: a run that failed with a known
//! sign-in or limit error ([`kind_of`]) counts; the newest run on the same
//! workspace that got as far as Claude working ([`fine`]) clears it.

use crate::state::{self, Run, State};

/// What went wrong on a sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Claude's sign-in there was refused (it expired or was revoked).
    SignIn,
    /// A usage or spend limit was reached.
    Limit,
}

impl Kind {
    pub fn key(self) -> &'static str {
        match self {
            Kind::SignIn => "sign_in",
            Kind::Limit => "limit",
        }
    }
}

/// Trouble standing on one workspace.
#[derive(Debug, Clone, PartialEq)]
pub struct Trouble {
    pub workspace: String,
    /// The Sprite of its newest failed run (what the person signs in on).
    pub sandbox: String,
    pub kind: Kind,
    /// The failed runs since it started, newest first.
    pub runs: Vec<String>,
    /// The newest failed run's error, cleaned.
    pub error: String,
    /// When the first failed run of the streak began (ms).
    pub since: i64,
    /// When the newest failed run last changed (ms).
    pub last_at: i64,
    /// A newer run there is on its way (queued or starting): it will tell.
    pub probing: bool,
}

impl Trouble {
    /// A key that is the same while this streak stands.
    pub fn key(&self) -> String {
        let first = self.runs.last().map_or("", String::as_str);
        format!("trouble:{}:{}:{first}", self.workspace, self.kind.key())
    }

    /// The banner's heading.
    pub fn title(&self) -> String {
        match self.kind {
            Kind::SignIn => format!("Claude isn't signed in on {}", self.sandbox),
            Kind::Limit => format!("{} hit a usage limit", self.sandbox),
        }
    }

    /// What happened and what waits, in a sentence or two.
    pub fn detail(&self) -> String {
        let n = self.runs.len();
        let runs = if n == 1 {
            "1 run failed".to_owned()
        } else {
            format!("{n} runs failed")
        };
        match self.kind {
            Kind::SignIn => format!(
                "{runs} because its Claude sign-in was refused. Scheduled runs there wait until \
                 you sign in again."
            ),
            Kind::Limit => format!(
                "{runs} because a usage or spend limit was reached ({}). Scheduled runs there wait \
                 until the limit is raised or resets.",
                self.error
            ),
        }
    }

    /// What to do, step by step.
    pub fn steps(&self) -> String {
        match self.kind {
            Kind::SignIn => format!(
                "On your computer, run: sprite console -s {} → claude auth login → open the link, \
                 approve, paste the code back → claude auth status --text (it should name your \
                 account) → exit. Then tap Try again.",
                self.sandbox
            ),
            Kind::Limit => "Raise or remove the limit (for an API key, in the Anthropic \
                            Console where its workspace's limits are set), or wait for it to \
                            reset. Then tap Try again."
                .to_owned(),
        }
    }
}

/// How long a held workspace waits before one scheduled run is let through
/// to see whether it was fixed (ms).
pub const PROBE_AFTER_MS: i64 = 3 * 3600 * 1000;
/// Runs older than this are not read (ms): trouble with nothing newer goes.
pub const WINDOW_MS: i64 = 7 * 24 * 3600 * 1000;

const SIGN_IN: [&str; 7] = [
    "authentication_failed",
    "authentication_error",
    "oauth token has expired",
    "please run /login",
    "invalid api key",
    "not logged in",
    "invalid x-api-key",
];
const LIMIT: [&str; 4] = [
    "usage limit",
    "spend limit",
    "credit balance is too low",
    "rate_limit_exceeded_billing",
];

/// What a run's failure says, if it is one only the owner can fix. Only a
/// run that went wrong is read (a report that mentions limits is not one).
pub fn kind_of(r: &Run) -> Option<Kind> {
    let stopped = r.waits_for_you() && r.needs_you_reason == "stopped";
    let bad_claim = r
        .claim
        .as_ref()
        .is_some_and(|c| matches!(c.status.as_str(), "failed" | "blocked"));
    let ended_badly = !r.is_active()
        && (r.failed() || state::BAD_ENDS.contains(&r.end_reason.as_str()) || bad_claim);
    if !stopped && !ended_badly {
        return None;
    }
    let said = [r.needs_you_text.as_str(), r.error.as_str(), r.said()]
        .join("\n")
        .to_lowercase();
    if SIGN_IN.iter().any(|p| said.contains(p)) {
        Some(Kind::SignIn)
    } else if LIMIT.iter().any(|p| said.contains(p)) {
        Some(Kind::Limit)
    } else {
        None
    }
}

/// A run that got as far as Claude working, without a known failure.
fn fine(r: &Run) -> bool {
    match r.state.as_str() {
        state::WORKING | state::NEEDS_YOU | state::PARKED | state::CLOSING => true,
        state::ENDED => matches!(r.end_reason.as_str(), "reported" | "timed_out"),
        _ => false,
    }
}

/// The error a banner quotes: the part that names the limit.
fn quoted(r: &Run) -> String {
    let all = [r.error.as_str(), r.said(), r.needs_you_text.as_str()];
    let text = all
        .iter()
        .find(|t| {
            let t = t.to_lowercase();
            LIMIT.iter().chain(SIGN_IN.iter()).any(|p| t.contains(p))
        })
        .copied()
        .unwrap_or("");
    // The API's own message, when the text carries one.
    let msg = text
        .split("\"message\":\"")
        .nth(1)
        .and_then(|m| m.split('"').next())
        .unwrap_or(text);
    crate::text::clean(msg, 160)
}

/// The trouble standing on each workspace, newest first. `now` in ms.
pub fn find(st: &State, now: i64) -> Vec<Trouble> {
    let mut by_ws: std::collections::BTreeMap<&str, Vec<&Run>> = Default::default();
    for r in st.runs.values() {
        if r.workspace.is_empty() || now - r.last_at() > WINDOW_MS {
            continue;
        }
        by_ws.entry(&r.workspace).or_default().push(r);
    }
    let mut out = Vec::new();
    for (ws, mut runs) in by_ws {
        runs.sort_by_key(|r| (-r.queued_at.max(r.started_at), r.id.clone()));
        let mut t: Option<Trouble> = None;
        let mut probing = false;
        for r in runs {
            if let Some(kind) = kind_of(r) {
                let begun = if r.started_at > 0 {
                    r.started_at
                } else {
                    r.queued_at
                };
                match &mut t {
                    None => {
                        t = Some(Trouble {
                            workspace: ws.to_owned(),
                            sandbox: if r.sprite.is_empty() { ws } else { &r.sprite }.to_owned(),
                            kind,
                            runs: vec![r.id.clone()],
                            error: quoted(r),
                            since: begun,
                            last_at: r.last_at(),
                            probing,
                        })
                    }
                    Some(t) => {
                        t.runs.push(r.id.clone());
                        t.since = begun;
                    }
                }
            } else if fine(r) {
                break;
            } else if r.is_active() && t.is_none() {
                // Queued or starting, newer than any failure: it will tell.
                probing = true;
            }
        }
        out.extend(t);
    }
    out.sort_by_key(|t| -t.last_at);
    out
}

/// Whether a scheduled run on `workspace` should wait: trouble stands
/// there, and it was seen less than [`PROBE_AFTER_MS`] ago or a run there
/// is already on its way to tell.
pub fn holds<'a>(troubles: &'a [Trouble], workspace: &str, now: i64) -> Option<&'a Trouble> {
    troubles
        .iter()
        .find(|t| t.workspace == workspace)
        .filter(|t| t.probing || now - t.last_at < PROBE_AFTER_MS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Claim, Outcome};

    const H: i64 = 3600 * 1000;

    fn run(id: &str, ws: &str, at: i64) -> Run {
        Run {
            id: id.into(),
            workspace: ws.into(),
            sprite: ws.into(),
            queued_at: at,
            started_at: at + 1000,
            updated_at: at + 2000,
            ..Default::default()
        }
    }

    fn parked_signed_out(id: &str, ws: &str, at: i64) -> Run {
        Run {
            state: state::PARKED.into(),
            needs_you_reason: "stopped".into(),
            needs_you_text: "The turn failed: authentication_failed".into(),
            error: "authentication_failed".into(),
            ..run(id, ws, at)
        }
    }

    fn done(id: &str, ws: &str, at: i64) -> Run {
        Run {
            state: state::ENDED.into(),
            end_reason: "reported".into(),
            claim: Some(Claim {
                status: "done".into(),
                summary: "Checked your API usage limits: fine.".into(),
                ..Default::default()
            }),
            outcome: Outcome {
                state: "done".into(),
                ..Default::default()
            },
            ..run(id, ws, at)
        }
    }

    fn state_of(runs: Vec<Run>) -> State {
        let mut st = State::default();
        for r in runs {
            st.runs.insert(r.id.clone(), r);
        }
        st
    }

    #[test]
    fn reads_the_failures_only_the_owner_can_fix() {
        assert_eq!(kind_of(&parked_signed_out("a", "p", 0)), Some(Kind::SignIn));
        let lost = Run {
            state: state::ENDED.into(),
            end_reason: "lost".into(),
            error: "exited with code 1: API Error: 400 You have reached your specified \
                    workspace API usage limits."
                .into(),
            ..run("b", "p", 0)
        };
        assert_eq!(kind_of(&lost), Some(Kind::Limit));
        let planning = Run {
            state: state::ENDED.into(),
            end_reason: "reported".into(),
            claim: Some(Claim {
                status: "failed".into(),
                summary: "Planning failed: the model API answered 400: {\"type\":\"error\",\
                          \"error\":{\"type\":\"invalid_request_error\",\"message\":\"You have \
                          reached your specified workspace API usage limits.\"}}"
                    .into(),
                ..Default::default()
            }),
            outcome: Outcome {
                state: "failed".into(),
                ..Default::default()
            },
            ..run("c", "p", 0)
        };
        assert_eq!(kind_of(&planning), Some(Kind::Limit));
        assert_eq!(
            quoted(&planning),
            "You have reached your specified workspace API usage limits."
        );
        // A good report that only mentions limits is not a failure.
        assert_eq!(kind_of(&done("d", "p", 0)), None);
    }

    #[test]
    fn a_streak_stands_until_a_run_gets_through() {
        let st = state_of(vec![
            done("ok", "personal", 0),
            parked_signed_out("a", "personal", 10 * H),
            parked_signed_out("b", "personal", 12 * H),
            done("other", "construct", 13 * H),
        ]);
        let t = find(&st, 13 * H);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].workspace, "personal");
        assert_eq!(t[0].kind, Kind::SignIn);
        assert_eq!(t[0].runs, vec!["b".to_owned(), "a".to_owned()]);
        assert_eq!(t[0].since, 10 * H + 1000);
        assert_eq!(t[0].title(), "Claude isn't signed in on personal");
        assert!(t[0].detail().starts_with("2 runs failed"));
        assert!(t[0].steps().contains("sprite console -s personal"));
        // Held right after, let through once PROBE_AFTER_MS has passed.
        assert!(holds(&t, "personal", 13 * H).is_some());
        assert!(holds(&t, "construct", 13 * H).is_none());
        assert!(holds(&t, "personal", 12 * H + 2000 + PROBE_AFTER_MS).is_none());

        // A run that gets through clears it.
        let mut st = st;
        st.runs.insert("c".into(), done("c", "personal", 14 * H));
        assert!(find(&st, 14 * H).is_empty());
    }

    #[test]
    fn a_run_on_its_way_holds_the_rest() {
        let queued = Run {
            state: state::QUEUED.into(),
            ..run("q", "personal", 20 * H)
        };
        let st = state_of(vec![parked_signed_out("a", "personal", 10 * H), queued]);
        let t = find(&st, 20 * H);
        assert!(t[0].probing);
        assert!(holds(&t, "personal", 20 * H).is_some());
        // Old trouble is let go.
        assert!(find(&st, 10 * H + WINDOW_MS + 3000).is_empty());
    }
}
