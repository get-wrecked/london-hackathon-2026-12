//! The actions sink in C: a vtable the session's scheduler calls, one
//! action at a time, from its own thread.

use std::ffi::c_void;

use policy_sdk::input::{Action, ActionsSink, Control};

use crate::{SDK_APPLIED, SDK_INVALID, SDK_OK, SDK_REFUSED, sdk_session};

/// What an action is.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum sdk_action_kind {
    /// A key or button, `usage`, pressed or released (`pressed`).
    Button,
    /// The mouse moved by `dx`, `dy` counts.
    Move,
    /// Another axis, `usage`, moved by `delta` in its units: the wheel's
    /// notches, + up; AC Pan's, + right.
    Axis,
}

/// One action the scheduler injects, in the wire's vocabulary: `device`
/// is the index in the session's device table, `usage` the control's HID
/// extended usage (the page in the high 16 bits), for `Button` and `Axis`;
/// `pressed` for `Button`; `delta` for `Axis`; `dx`, `dy` for `Move`. The
/// other fields are zero.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct sdk_action {
    pub kind: sdk_action_kind,
    pub device: u8,
    pub usage: u32,
    pub pressed: bool,
    pub delta: i32,
    pub dx: i32,
    pub dy: i32,
}

/// Where the session injects. `apply` returns `SDK_APPLIED`, `SDK_REFUSED`
/// (not injected: a key the host blocks, a usage it does not know; a press
/// is asked again with the next state) or a negative code (a failure: the
/// state ends, and what the host holds is pressed again by the next). It
/// runs on the session's thread. `destroy(ctx)` runs when the sink is
/// dropped, at the session's end.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct sdk_actions_sink {
    pub ctx: *mut c_void,
    pub apply: Option<unsafe extern "C" fn(ctx: *mut c_void, action: *const sdk_action) -> i32>,
    pub destroy: Option<unsafe extern "C" fn(ctx: *mut c_void)>,
}

struct Foreign(sdk_actions_sink);

// The host's `ctx` is used from the scheduler's thread only, one call at
// a time; the host promised as much by passing it.
unsafe impl Send for Foreign {}

impl ActionsSink for Foreign {
    fn apply(&mut self, action: &Action) -> Result<bool, Box<dyn std::error::Error>> {
        let Some(apply) = self.0.apply else {
            return Err("the sink has no apply".into());
        };
        let action = translate(action);
        match unsafe { apply(self.0.ctx, &action) } {
            SDK_APPLIED => Ok(true),
            SDK_REFUSED => Ok(false),
            code => Err(format!("the sink failed ({code})").into()),
        }
    }
}

impl Drop for Foreign {
    fn drop(&mut self) {
        if let Some(destroy) = self.0.destroy {
            unsafe { destroy(self.0.ctx) }
        }
    }
}

/// `action` as the C struct: a field copy.
fn translate(action: &Action) -> sdk_action {
    let blank = sdk_action {
        kind: sdk_action_kind::Button,
        device: 0,
        usage: 0,
        pressed: false,
        delta: 0,
        dx: 0,
        dy: 0,
    };
    match *action {
        Action::Button {
            control: Control { device, usage },
            pressed,
        } => sdk_action {
            kind: sdk_action_kind::Button,
            device,
            usage,
            pressed,
            ..blank
        },
        Action::Move { device, dx, dy } => sdk_action {
            kind: sdk_action_kind::Move,
            device,
            dx,
            dy,
            ..blank
        },
        Action::Axis {
            control: Control { device, usage },
            delta,
        } => sdk_action {
            kind: sdk_action_kind::Axis,
            device,
            usage,
            delta,
            ..blank
        },
    }
}

/// Realize the model's steps through `sink`, from now on, in a thread of
/// the session's. Once per session.
///
/// # Safety
/// `session` must come from `sdk_connect`; `sink.ctx` must stay valid
/// until `destroy` has run.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_set_actions_sink(
    session: *mut sdk_session,
    sink: sdk_actions_sink,
) -> i32 {
    let Some(s) = (unsafe { session.as_ref() }) else {
        return SDK_INVALID;
    };
    if sink.apply.is_none() {
        return SDK_INVALID;
    }
    // The bind spawns the scheduler: on the library's runtime, which the
    // host's thread is not in.
    let _runtime = crate::runtime().enter();
    match s.session.set_actions_sink(Foreign(sink)) {
        Ok(()) => SDK_OK,
        Err(_) => SDK_INVALID,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use policy_proto::hid;

    #[test]
    fn actions_translate_to_the_c_vocabulary() {
        let w = Control {
            device: 0,
            usage: 0x0007_001a,
        };
        let key = translate(&Action::Button {
            control: w,
            pressed: true,
        });
        assert_eq!(
            (key.kind, key.device, key.usage, key.pressed),
            (sdk_action_kind::Button, 0, 0x0007_001a, true)
        );
        let motion = translate(&Action::Move {
            device: 1,
            dx: 3,
            dy: -1,
        });
        assert_eq!(
            (motion.kind, motion.device, motion.dx, motion.dy),
            (sdk_action_kind::Move, 1, 3, -1)
        );
        let wheel = translate(&Action::Axis {
            control: Control {
                device: 1,
                usage: hid::WHEEL,
            },
            delta: 2,
        });
        assert_eq!(
            (wheel.kind, wheel.usage, wheel.delta),
            (sdk_action_kind::Axis, hid::WHEEL, 2)
        );
    }
}
