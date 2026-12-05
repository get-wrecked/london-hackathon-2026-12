//! The device sinks in C: one vtable per device, which the session's
//! scheduler calls with the device's state, from its own thread.

use std::ffi::{c_char, c_void};

use policy_sdk::input::{ApplyError, DeviceSink};

use crate::{SDK_INVALID, SDK_OK, sdk_connection, string_in};

/// One axis of a device as its sink is given it: the axis's HID extended
/// usage (the page in the high 16 bits) and its count, the deltas summed
/// since the sinks were set, from zero, wrapping.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct sdk_axis {
    pub usage: u32,
    pub count: i32,
}

/// Where the session brings one device to its states. `apply` is given
/// the `n_buttons` usages the device holds, every one of them (one held
/// before and absent now is released), and its `n_axes` axes with their
/// counts: the host injects what each count moved by since the last
/// call, and takes the count as reached whatever became of the
/// injection. A button the host does not inject is not held, and comes
/// again with every state that holds it. `apply` returns `SDK_OK`, or a
/// negative code for a device that cannot go on, which ends the session:
/// a failure that passes is the host's to let go. The
/// arrays are the session's, valid for the call. It runs on the session's
/// thread. `destroy(ctx)` runs once, when the sink is dropped: on that
/// thread at the session's end, or on the host's in the call that
/// refuses the sink or frees its connection. Neither may call
/// `sdk_session_join` or `sdk_session_free`: they wait for the thread
/// the callback is on.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct sdk_device_sink {
    pub ctx: *mut c_void,
    pub apply: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            buttons: *const u32,
            n_buttons: usize,
            axes: *const sdk_axis,
            n_axes: usize,
        ) -> i32,
    >,
    pub destroy: Option<unsafe extern "C" fn(ctx: *mut c_void)>,
}

struct Foreign(sdk_device_sink);

// The host's `ctx` is used from one thread at a time: the scheduler's,
// or the one that drops the sink. The host promised as much by passing
// it.
unsafe impl Send for Foreign {}

impl DeviceSink for Foreign {
    fn apply(&mut self, buttons: &[u32], axes: &[(u32, i32)]) -> Result<(), ApplyError> {
        let Some(apply) = self.0.apply else {
            return Err(anyhow::anyhow!("the sink has no apply").into());
        };
        let axes: Vec<sdk_axis> = axes
            .iter()
            .map(|&(usage, count)| sdk_axis { usage, count })
            .collect();
        let code = unsafe {
            apply(
                self.0.ctx,
                buttons.as_ptr(),
                buttons.len(),
                axes.as_ptr(),
                axes.len(),
            )
        };
        match code {
            SDK_OK => Ok(()),
            code => Err(anyhow::anyhow!("the sink failed ({code})").into()),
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

/// Bind `sink` to the device named `device` (`sdk_connection_device`):
/// once the session is started, the device is realized through it, in a
/// thread of the session's. Every device must be given one by
/// `sdk_session_start`, which is where a name that is no device's or is
/// given twice, or a device left out, is refused. The sink is the
/// library's from the call on, whatever it returns: on `SDK_INVALID` (a
/// null pointer, a name that is not UTF-8, a sink with no `apply`) it is
/// destroyed, as it is when the start refuses it or the connection is
/// freed unstarted.
///
/// # Safety
/// `connection` must come from `sdk_connect`; `device` must be
/// NUL-terminated; `sink.ctx` must stay valid until its `destroy` has
/// run.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sdk_set_device_sink(
    connection: *mut sdk_connection,
    device: *const c_char,
    sink: sdk_device_sink,
) -> i32 {
    // Taken first, so that every way out destroys it.
    let sink = Foreign(sink);
    let Some(c) = (unsafe { connection.as_mut() }) else {
        return SDK_INVALID;
    };
    let Some(name) = (unsafe { string_in(device) }) else {
        return SDK_INVALID;
    };
    if sink.0.apply.is_none() {
        return SDK_INVALID;
    }
    let name = name.to_owned();
    c.bind(|builder| builder.device(name, sink));
    SDK_OK
}

#[cfg(test)]
mod tests {
    use super::*;
    use policy_proto::hid;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// What a host's `apply` saw, and how many times its `destroy` ran.
    #[derive(Default)]
    struct Host {
        buttons: Vec<u32>,
        axes: Vec<sdk_axis>,
        destroyed: AtomicUsize,
    }

    unsafe extern "C" fn apply(
        ctx: *mut c_void,
        buttons: *const u32,
        n_buttons: usize,
        axes: *const sdk_axis,
        n_axes: usize,
    ) -> i32 {
        let host = unsafe { &mut *ctx.cast::<Host>() };
        host.buttons = unsafe { std::slice::from_raw_parts(buttons, n_buttons) }.to_vec();
        host.axes = unsafe { std::slice::from_raw_parts(axes, n_axes) }.to_vec();
        // A held F12 is this host's failure.
        if host.buttons.contains(&0x0007_0045) {
            -7
        } else {
            SDK_OK
        }
    }

    unsafe extern "C" fn destroy(ctx: *mut c_void) {
        unsafe { &*ctx.cast::<Host>() }
            .destroyed
            .fetch_add(1, Ordering::Relaxed);
    }

    #[test]
    fn a_state_reaches_the_host_as_arrays_and_its_code_comes_back() {
        let mut host = Host::default();
        let mut sink = Foreign(sdk_device_sink {
            ctx: (&raw mut host).cast(),
            apply: Some(apply),
            destroy: Some(destroy),
        });
        sink.apply(&[0x0007_001a], &[(hid::MOUSE_X, 12), (hid::WHEEL, -1)])
            .unwrap();
        assert!(sink.apply(&[0x0007_0045], &[]).is_err());
        // An empty state is two empty arrays, not a crash.
        sink.apply(&[], &[]).unwrap();
        drop(sink);
        assert_eq!(host.destroyed.load(Ordering::Relaxed), 1);
        assert!(host.buttons.is_empty() && host.axes.is_empty());
    }

    #[test]
    fn a_refused_bind_destroys_the_sink() {
        let mut host = Host::default();
        let sink = sdk_device_sink {
            ctx: (&raw mut host).cast(),
            apply: Some(apply),
            destroy: Some(destroy),
        };
        // No connection: refused, and the sink destroyed.
        let code = unsafe { sdk_set_device_sink(std::ptr::null_mut(), c"keyboard".as_ptr(), sink) };
        assert_eq!(code, SDK_INVALID);
        assert_eq!(host.destroyed.load(Ordering::Relaxed), 1);
    }
}
