//! Backwards-compatible virtual pointer input facade over [`crate::input::qmp_mouse`].

pub(crate) use crate::input::qmp_mouse::send_mouse_blocking as send_blocking;
pub use crate::input::qmp_mouse::{check_qmp_reply, qmp_input_send_event};
