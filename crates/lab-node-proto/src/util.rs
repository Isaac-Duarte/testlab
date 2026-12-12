//! Tiny shared lock-unpoisoning, credit-accounting, and Protocol v2 JSON frame send helpers used
//! by both the controller (`lab-node`) and worker (`lab-node-worker`) session loops.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use tokio::sync::{Semaphore, mpsc};

use crate::protocol::{NodeMessage, WsFrame};

/// Add peer-granted stream send credits up to `2 * credit_window` to bound permits against
/// malicious or buggy peers.
pub fn add_bounded_credits(credits: &Semaphore, bytes: u32, credit_window: u32) {
    let max_permits = u64::from(credit_window).saturating_mul(2).max(1);
    let current = credits.available_permits() as u64;
    let room = max_permits.saturating_sub(current);
    let to_add = u64::from(bytes).min(room) as usize;
    if to_add > 0 {
        credits.add_permits(to_add);
    }
}

/// Atomically subtract `amount` from `counter`, saturating at `0`.
pub fn saturating_sub_atomic(counter: &AtomicU64, amount: u64) {
    let mut cur = counter.load(Ordering::Acquire);
    loop {
        let next = cur.saturating_sub(amount);
        match counter.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(observed) => cur = observed,
        }
    }
}

/// Error returned by [`send_json`] when JSON serialization fails or the outbound channel is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendJsonError;

impl std::fmt::Display for SendJsonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("failed to serialize or enqueue Protocol v2 JSON frame")
    }
}

impl std::error::Error for SendJsonError {}

/// Serialize `msg` as JSON and send it on a bounded [`WsFrame`] channel.
pub async fn send_json(tx: &mpsc::Sender<WsFrame>, msg: &NodeMessage) -> Result<(), SendJsonError> {
    let text = serde_json::to_string(msg).map_err(|_| SendJsonError)?;
    tx.send(WsFrame::Text(text))
        .await
        .map_err(|_| SendJsonError)
}

/// Best-effort non-blocking serialize and enqueue of `msg` onto a [`WsFrame`] channel.
pub fn try_send_json(tx: &mpsc::Sender<WsFrame>, msg: &NodeMessage) {
    if let Ok(text) = serde_json::to_string(msg) {
        let _ = tx.try_send(WsFrame::Text(text));
    }
}

/// Acquire a [`Mutex`], recovering the inner guard if a previous holder panicked.
pub fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Acquire an [`RwLock`] read guard, recovering if poisoned.
pub fn read_unpoison<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Acquire an [`RwLock`] write guard, recovering if poisoned.
pub fn write_unpoison<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(std::sync::PoisonError::into_inner)
}
