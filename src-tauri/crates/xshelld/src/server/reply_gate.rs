//! The platform seam of Chat View replies (Lesani/xshell#106, #40): whether a Terminal's
//! input takes a reply now, judged after its screen showed the agent's composer.
//!
//! The reply queue (`replies`) asks [`ReplyGate::check`] only once the screen check passed,
//! so a gate never runs on every output kick, and it must stay cheap: no helper process.
//! A Unix PTY takes a reply whenever the screen says so ([`UnixGate`]). A Windows ConPTY's
//! agent may read key events instead of terminal input; [`WindowsGate`] answers from the
//! last reading of the console's input mode a delivery took (the fresh reading stays inside
//! each write, `Terminal::start_delivery`), and classifies a delivery that found no VT input.
//! W1 decides per agent whether no VT input means "later" or "never" by changing only
//! [`WindowsGate`].

use super::terminal::Terminal;
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_protocol::msg::ReturnReason;

/// Whether a reply may be typed into a Terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Readiness {
    /// Now: its delivery may start.
    Now,
    /// Not yet: look again when something changes (a kick), and at the latest at the given
    /// time, if any.
    Later(Option<Instant>),
    /// Never: the reply is refused (at admission) or returned (while it waits).
    Never(ReturnReason),
}

/// The platform's part of a Terminal's readiness for a reply. Cheap: no process, no I/O.
pub(crate) trait ReplyGate: Send + Sync {
    /// Asked after the screen showed the agent's composer.
    fn check(&self, t: &Terminal) -> Readiness;
    /// What a delivery that read no VT input (`SUBMIT_NO_VT_INPUT`, nothing typed) means for
    /// the reply.
    fn no_vt_input(&self, t: &Terminal) -> Readiness;
}

/// A PTY: its input takes a reply whenever the screen does.
pub(crate) struct UnixGate;

impl ReplyGate for UnixGate {
    fn check(&self, _: &Terminal) -> Readiness {
        Readiness::Now
    }

    fn no_vt_input(&self, _: &Terminal) -> Readiness {
        // A PTY has no input mode; a reading that says otherwise is a fault.
        Readiness::Never(ReturnReason::NoVtInput)
    }
}

/// What a console without VT input means for a waiting reply (W1 decides it per agent).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoVt {
    /// Returned with `no-vt-input` (R1: every agent).
    Never,
    /// Waits, and is read again once the cached refusal has expired.
    #[allow(dead_code)]
    Later,
}

/// A ConPTY: the last reading of the agent console's input mode (`Terminal::input_mode`),
/// taken by a delivery. A refusal within `refusal_ttl` answers at once, without reading again.
pub(crate) struct WindowsGate {
    pub refusal_ttl: Duration,
    pub no_vt: NoVt,
}

impl WindowsGate {
    fn refused(&self, t: &Terminal) -> Readiness {
        match self.no_vt {
            NoVt::Never => Readiness::Never(ReturnReason::NoVtInput),
            // Read again once the cached refusal has expired: neither a helper on every kick
            // nor a wait for a kick on a quiet Terminal.
            NoVt::Later => Readiness::Later(Some(
                t.last_mode_refusal(self.refusal_ttl)
                    .map_or_else(Instant::now, |at| at + self.refusal_ttl),
            )),
        }
    }
}

impl ReplyGate for WindowsGate {
    fn check(&self, t: &Terminal) -> Readiness {
        match t.last_mode_refusal(self.refusal_ttl) {
            Some(_) => self.refused(t),
            None => Readiness::Now,
        }
    }

    fn no_vt_input(&self, t: &Terminal) -> Readiness {
        self.refused(t)
    }
}

/// Test hook: a gate that answers what this says for a Terminal (by UUID).
#[doc(hidden)]
#[derive(Clone)]
pub struct GateOverride(pub Arc<dyn Fn(Uuid) -> GateAnswer + Send + Sync>);

impl std::fmt::Debug for GateOverride {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GateOverride")
    }
}

/// A [`GateOverride`]'s answer.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateAnswer {
    Now,
    /// Not yet; look again after this long.
    Later(Duration),
    /// Never: no VT input.
    NoVtInput,
}

impl ReplyGate for GateOverride {
    fn check(&self, t: &Terminal) -> Readiness {
        match (self.0)(t.id) {
            GateAnswer::Now => Readiness::Now,
            GateAnswer::Later(after) => Readiness::Later(Some(Instant::now() + after)),
            GateAnswer::NoVtInput => Readiness::Never(ReturnReason::NoVtInput),
        }
    }

    fn no_vt_input(&self, t: &Terminal) -> Readiness {
        match self.check(t) {
            Readiness::Now => Readiness::Never(ReturnReason::NoVtInput),
            r => r,
        }
    }
}

/// The gate a Daemon with `cfg` uses: the override, else the Windows gate where replies read
/// the console's input mode, else the Unix gate.
pub(crate) fn for_config(cfg: &super::Config) -> Box<dyn ReplyGate> {
    if let Some(g) = &cfg.reply_gate {
        return Box::new(g.clone());
    }
    match cfg.input_mode {
        super::InputModeGate::Off => Box::new(UnixGate),
        _ => Box::new(WindowsGate {
            refusal_ttl: cfg.mode_refusal_ttl,
            no_vt: NoVt::Never,
        }),
    }
}
