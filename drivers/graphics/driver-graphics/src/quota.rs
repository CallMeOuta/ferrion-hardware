// SPDX-License-Identifier: GPL-2.0-only
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use syscall::{ENOMEM, Error, Result};

use crate::syncobj::FenceLeaf;

pub const MAX_CONTROL_DISPLAY_HOLDERS: usize = 16;

pub const MAX_MAPPED_BYTES_PER_HANDLE: u64 = 512 * 1024 * 1024;
pub const MAX_MAPPED_BYTES_PER_UID: u64 = 1024 * 1024 * 1024;
pub const COMPOSITOR_WINDOW_RESERVE_BYTES: u64 = 256 * 1024 * 1024;

pub const MAX_BLOB_BYTES_PER_HANDLE: u64 = 512 * 1024 * 1024;
pub const MAX_BLOB_BYTES_PER_UID: u64 = 1024 * 1024 * 1024;
pub const MAX_BLOB_BYTES_GLOBAL: u64 = 2048 * 1024 * 1024;
pub const COMPOSITOR_BLOB_BYTES_RESERVE: u64 = 256 * 1024 * 1024;
pub const MAX_BLOBS_PER_UID: usize = 4096;

pub const MAX_RENDER_HANDLES_PER_UID: usize = 64;
pub const MAX_RENDER_HANDLES_GLOBAL: usize = 512;
pub const COMPOSITOR_HANDLES_RESERVE: usize = 16;

pub const MAX_CONTEXTS_PER_UID: usize = 32;
pub const MAX_CONTEXTS_GLOBAL: usize = 256;
pub const COMPOSITOR_CONTEXTS_RESERVE: usize = 8;

pub const MAX_IN_FLIGHT_SUBMITS_PER_HANDLE: usize = 32;
pub const MAX_IN_FLIGHT_SUBMITS_PER_UID: usize = 64;
pub const MAX_IN_FLIGHT_SUBMITS_GLOBAL: usize = 256;
pub const COMPOSITOR_IN_FLIGHT_RESERVE: usize = 32;
pub const MAX_PENDING_EXECBUF_WAITS_PER_HANDLE: usize = 64;

const SHARED_BLOB_BYTES_LIMIT: u64 = MAX_BLOB_BYTES_GLOBAL - COMPOSITOR_BLOB_BYTES_RESERVE;
const SHARED_HANDLES_LIMIT: usize = MAX_RENDER_HANDLES_GLOBAL - COMPOSITOR_HANDLES_RESERVE;
const SHARED_CONTEXTS_LIMIT: usize = MAX_CONTEXTS_GLOBAL - COMPOSITOR_CONTEXTS_RESERVE;
const SHARED_IN_FLIGHT_LIMIT: usize = MAX_IN_FLIGHT_SUBMITS_GLOBAL - COMPOSITOR_IN_FLIGHT_RESERVE;

const _: () = assert!(MAX_CONTROL_DISPLAY_HOLDERS > 0);
const _: () = assert!(COMPOSITOR_BLOB_BYTES_RESERVE < MAX_BLOB_BYTES_GLOBAL);
const _: () = assert!(COMPOSITOR_HANDLES_RESERVE < MAX_RENDER_HANDLES_GLOBAL);
const _: () = assert!(COMPOSITOR_CONTEXTS_RESERVE < MAX_CONTEXTS_GLOBAL);
const _: () = assert!(COMPOSITOR_IN_FLIGHT_RESERVE < MAX_IN_FLIGHT_SUBMITS_GLOBAL);
const _: () = assert!(MAX_MAPPED_BYTES_PER_HANDLE <= MAX_MAPPED_BYTES_PER_UID);
const _: () = assert!(MAX_BLOB_BYTES_PER_HANDLE <= MAX_BLOB_BYTES_PER_UID);
const _: () = assert!(MAX_IN_FLIGHT_SUBMITS_PER_HANDLE <= MAX_IN_FLIGHT_SUBMITS_PER_UID);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QuotaBucket {
    Compositor,
    Client(u32),
}

#[derive(Debug, Default)]
struct UidBlobUsage {
    blobs: usize,
    blob_bytes: u64,
}

#[derive(Debug, Default)]
struct BlobLedger {
    by_uid: HashMap<u32, UidBlobUsage>,
    client_blob_bytes: u64,
    total_blob_bytes: u64,
}

impl BlobLedger {
    fn acquire(&mut self, bucket: QuotaBucket, size: u64) -> Result<()> {
        let next_total = self
            .total_blob_bytes
            .checked_add(size)
            .ok_or_else(|| Error::new(ENOMEM))?;
        if next_total > MAX_BLOB_BYTES_GLOBAL {
            return Err(Error::new(ENOMEM));
        }
        match bucket {
            QuotaBucket::Compositor => {
                self.total_blob_bytes = next_total;
                assert!(self.total_blob_bytes <= MAX_BLOB_BYTES_GLOBAL);
                Ok(())
            }
            QuotaBucket::Client(uid) => {
                let next_client = self
                    .client_blob_bytes
                    .checked_add(size)
                    .ok_or_else(|| Error::new(ENOMEM))?;
                if next_client > SHARED_BLOB_BYTES_LIMIT {
                    return Err(Error::new(ENOMEM));
                }
                let (cur_blobs, cur_bytes) = self
                    .by_uid
                    .get(&uid)
                    .map_or((0, 0), |entry| (entry.blobs, entry.blob_bytes));
                let next_uid_blobs = cur_blobs
                    .checked_add(1)
                    .ok_or_else(|| Error::new(ENOMEM))?;
                let next_uid_bytes = cur_bytes
                    .checked_add(size)
                    .ok_or_else(|| Error::new(ENOMEM))?;
                if next_uid_blobs > MAX_BLOBS_PER_UID || next_uid_bytes > MAX_BLOB_BYTES_PER_UID {
                    return Err(Error::new(ENOMEM));
                }
                let entry = self.by_uid.entry(uid).or_default();
                entry.blobs = next_uid_blobs;
                entry.blob_bytes = next_uid_bytes;
                self.client_blob_bytes = next_client;
                self.total_blob_bytes = next_total;
                assert!(self.client_blob_bytes <= SHARED_BLOB_BYTES_LIMIT);
                assert!(self.client_blob_bytes <= self.total_blob_bytes);
                assert!(self.total_blob_bytes <= MAX_BLOB_BYTES_GLOBAL);
                Ok(())
            }
        }
    }

    fn release(&mut self, bucket: QuotaBucket, size: u64) {
        assert!(self.total_blob_bytes >= size);
        self.total_blob_bytes -= size;
        if let QuotaBucket::Client(uid) = bucket {
            assert!(self.client_blob_bytes >= size);
            self.client_blob_bytes -= size;
            let remove_uid = if let Some(entry) = self.by_uid.get_mut(&uid) {
                assert!(entry.blobs >= 1);
                assert!(entry.blob_bytes >= size);
                entry.blobs -= 1;
                entry.blob_bytes -= size;
                entry.blobs == 0 && entry.blob_bytes == 0
            } else {
                panic!("blob quota release for missing uid");
            };
            if remove_uid {
                self.by_uid.remove(&uid);
            }
        }
        assert!(self.client_blob_bytes <= self.total_blob_bytes);
    }
}

#[derive(Debug)]
pub(crate) struct BlobQuotaGuard {
    ledger: Arc<Mutex<BlobLedger>>,
    bucket: QuotaBucket,
    size: u64,
}

impl Drop for BlobQuotaGuard {
    fn drop(&mut self) {
        if let Ok(mut ledger) = self.ledger.lock() {
            ledger.release(self.bucket, self.size);
        }
    }
}

#[derive(Debug, Default)]
struct UidClientUsage {
    handles: usize,
    contexts: usize,
    mapped_bytes: u64,
    in_flight: Vec<Arc<FenceLeaf>>,
}

impl UidClientUsage {
    fn is_empty(&self) -> bool {
        self.handles == 0
            && self.contexts == 0
            && self.mapped_bytes == 0
            && self.in_flight.is_empty()
    }
}

#[derive(Debug)]
pub(crate) struct GpuQuota {
    window_total: u64,
    shared_window_limit: u64,
    live_control_handles: usize,
    control_holders: Vec<usize>,
    blob_ledger: Arc<Mutex<BlobLedger>>,
    by_uid: HashMap<u32, UidClientUsage>,
    client_handles: usize,
    total_handles: usize,
    client_contexts: usize,
    total_contexts: usize,
    client_mapped_bytes: u64,
    total_mapped_bytes: u64,
    client_in_flight: Vec<Arc<FenceLeaf>>,
    compositor_in_flight: Vec<Arc<FenceLeaf>>,
}

impl GpuQuota {
    pub(crate) fn new(window_total: u64) -> Self {
        let reserve = COMPOSITOR_WINDOW_RESERVE_BYTES.min(window_total / 4);
        let shared_window_limit = window_total.saturating_sub(reserve);
        assert!(shared_window_limit <= window_total);
        Self {
            window_total,
            shared_window_limit,
            live_control_handles: 0,
            control_holders: Vec::with_capacity(MAX_CONTROL_DISPLAY_HOLDERS),
            blob_ledger: Arc::new(Mutex::new(BlobLedger::default())),
            by_uid: HashMap::new(),
            client_handles: 0,
            total_handles: 0,
            client_contexts: 0,
            total_contexts: 0,
            client_mapped_bytes: 0,
            total_mapped_bytes: 0,
            client_in_flight: Vec::with_capacity(SHARED_IN_FLIGHT_LIMIT),
            compositor_in_flight: Vec::with_capacity(MAX_IN_FLIGHT_SUBMITS_GLOBAL),
        }
    }

    pub(crate) fn acquire_control_handle(&mut self) -> Result<()> {
        if self.live_control_handles >= MAX_CONTROL_DISPLAY_HOLDERS {
            return Err(Error::new(ENOMEM));
        }
        self.live_control_handles += 1;
        assert!(self.live_control_handles <= MAX_CONTROL_DISPLAY_HOLDERS);
        Ok(())
    }

    pub(crate) fn latch_control_holder(&mut self, pid: usize) -> Result<()> {
        if self.control_holders.len() >= MAX_CONTROL_DISPLAY_HOLDERS {
            return Err(Error::new(ENOMEM));
        }
        self.control_holders.push(pid);
        assert!(self.control_holders.len() <= self.live_control_handles);
        assert!(self.control_holders.len() <= MAX_CONTROL_DISPLAY_HOLDERS);
        Ok(())
    }

    pub(crate) fn release_control_handle(&mut self, latched_pid: Option<usize>) {
        if let Some(pid) = latched_pid {
            let idx = self
                .control_holders
                .iter()
                .position(|&p| p == pid)
                .expect("latched control holder missing on close");
            self.control_holders.swap_remove(idx);
        }
        assert!(self.live_control_handles >= 1);
        self.live_control_handles -= 1;
        assert!(self.control_holders.len() <= self.live_control_handles);
    }

    pub(crate) fn bucket_for(&self, pid: usize, uid: u32) -> QuotaBucket {
        if self.control_holders.contains(&pid) {
            QuotaBucket::Compositor
        } else {
            QuotaBucket::Client(uid)
        }
    }

    fn cleanup_uid(&mut self, uid: u32) {
        if self.by_uid.get(&uid).is_some_and(UidClientUsage::is_empty) {
            self.by_uid.remove(&uid);
        }
    }

    pub(crate) fn acquire_handle(&mut self, bucket: QuotaBucket) -> Result<()> {
        if self.total_handles >= MAX_RENDER_HANDLES_GLOBAL {
            return Err(Error::new(ENOMEM));
        }
        match bucket {
            QuotaBucket::Compositor => {
                self.total_handles += 1;
                assert!(self.total_handles <= MAX_RENDER_HANDLES_GLOBAL);
                Ok(())
            }
            QuotaBucket::Client(uid) => {
                if self.client_handles >= SHARED_HANDLES_LIMIT {
                    return Err(Error::new(ENOMEM));
                }
                let cur_handles = self.by_uid.get(&uid).map_or(0, |entry| entry.handles);
                if cur_handles >= MAX_RENDER_HANDLES_PER_UID {
                    return Err(Error::new(ENOMEM));
                }
                let entry = self.by_uid.entry(uid).or_default();
                entry.handles += 1;
                self.client_handles += 1;
                self.total_handles += 1;
                assert!(self.client_handles <= SHARED_HANDLES_LIMIT);
                assert!(self.client_handles <= self.total_handles);
                assert!(self.total_handles <= MAX_RENDER_HANDLES_GLOBAL);
                Ok(())
            }
        }
    }

    pub(crate) fn release_handle(&mut self, bucket: QuotaBucket) {
        assert!(self.total_handles >= 1);
        self.total_handles -= 1;
        if let QuotaBucket::Client(uid) = bucket {
            assert!(self.client_handles >= 1);
            self.client_handles -= 1;
            let entry = self
                .by_uid
                .get_mut(&uid)
                .expect("handle quota release for missing uid");
            assert!(entry.handles >= 1);
            entry.handles -= 1;
            self.cleanup_uid(uid);
        }
        assert!(self.client_handles <= self.total_handles);
    }

    pub(crate) fn acquire_context(&mut self, bucket: QuotaBucket) -> Result<()> {
        if self.total_contexts >= MAX_CONTEXTS_GLOBAL {
            return Err(Error::new(ENOMEM));
        }
        match bucket {
            QuotaBucket::Compositor => {
                self.total_contexts += 1;
                assert!(self.total_contexts <= MAX_CONTEXTS_GLOBAL);
                Ok(())
            }
            QuotaBucket::Client(uid) => {
                if self.client_contexts >= SHARED_CONTEXTS_LIMIT {
                    return Err(Error::new(ENOMEM));
                }
                let cur_contexts = self.by_uid.get(&uid).map_or(0, |entry| entry.contexts);
                if cur_contexts >= MAX_CONTEXTS_PER_UID {
                    return Err(Error::new(ENOMEM));
                }
                let entry = self.by_uid.entry(uid).or_default();
                entry.contexts += 1;
                self.client_contexts += 1;
                self.total_contexts += 1;
                assert!(self.client_contexts <= SHARED_CONTEXTS_LIMIT);
                assert!(self.client_contexts <= self.total_contexts);
                assert!(self.total_contexts <= MAX_CONTEXTS_GLOBAL);
                Ok(())
            }
        }
    }

    pub(crate) fn release_context(&mut self, bucket: QuotaBucket) {
        assert!(self.total_contexts >= 1);
        self.total_contexts -= 1;
        if let QuotaBucket::Client(uid) = bucket {
            assert!(self.client_contexts >= 1);
            self.client_contexts -= 1;
            let entry = self
                .by_uid
                .get_mut(&uid)
                .expect("context quota release for missing uid");
            assert!(entry.contexts >= 1);
            entry.contexts -= 1;
            self.cleanup_uid(uid);
        }
        assert!(self.client_contexts <= self.total_contexts);
    }

    pub(crate) fn acquire_blob(
        &self,
        bucket: QuotaBucket,
        handle_client_blob_bytes: u64,
        size: u64,
    ) -> Result<BlobQuotaGuard> {
        if matches!(bucket, QuotaBucket::Client(_)) {
            let next_handle = handle_client_blob_bytes
                .checked_add(size)
                .ok_or_else(|| Error::new(ENOMEM))?;
            if next_handle > MAX_BLOB_BYTES_PER_HANDLE {
                return Err(Error::new(ENOMEM));
            }
        }
        let mut ledger = self.blob_ledger.lock().unwrap();
        ledger.acquire(bucket, size)?;
        Ok(BlobQuotaGuard {
            ledger: self.blob_ledger.clone(),
            bucket,
            size,
        })
    }

    pub(crate) fn acquire_mapped(
        &mut self,
        bucket: QuotaBucket,
        handle_client_mapped_bytes: u64,
        size: u64,
    ) -> Result<()> {
        let next_total = self
            .total_mapped_bytes
            .checked_add(size)
            .ok_or_else(|| Error::new(ENOMEM))?;
        if next_total > self.window_total {
            return Err(Error::new(ENOMEM));
        }
        match bucket {
            QuotaBucket::Compositor => {
                self.total_mapped_bytes = next_total;
                assert!(self.total_mapped_bytes <= self.window_total);
                Ok(())
            }
            QuotaBucket::Client(uid) => {
                let next_handle = handle_client_mapped_bytes
                    .checked_add(size)
                    .ok_or_else(|| Error::new(ENOMEM))?;
                if next_handle > MAX_MAPPED_BYTES_PER_HANDLE {
                    return Err(Error::new(ENOMEM));
                }
                let next_client = self
                    .client_mapped_bytes
                    .checked_add(size)
                    .ok_or_else(|| Error::new(ENOMEM))?;
                if next_client > self.shared_window_limit {
                    return Err(Error::new(ENOMEM));
                }
                let cur_uid = self.by_uid.get(&uid).map_or(0, |entry| entry.mapped_bytes);
                let next_uid = cur_uid
                    .checked_add(size)
                    .ok_or_else(|| Error::new(ENOMEM))?;
                if next_uid > MAX_MAPPED_BYTES_PER_UID {
                    return Err(Error::new(ENOMEM));
                }
                let entry = self.by_uid.entry(uid).or_default();
                entry.mapped_bytes = next_uid;
                self.client_mapped_bytes = next_client;
                self.total_mapped_bytes = next_total;
                assert!(self.client_mapped_bytes <= self.shared_window_limit);
                assert!(self.client_mapped_bytes <= self.total_mapped_bytes);
                assert!(self.total_mapped_bytes <= self.window_total);
                Ok(())
            }
        }
    }

    pub(crate) fn release_mapped(&mut self, bucket: QuotaBucket, size: u64) {
        assert!(self.total_mapped_bytes >= size);
        self.total_mapped_bytes -= size;
        if let QuotaBucket::Client(uid) = bucket {
            assert!(self.client_mapped_bytes >= size);
            self.client_mapped_bytes -= size;
            let entry = self
                .by_uid
                .get_mut(&uid)
                .expect("mapped quota release for missing uid");
            assert!(entry.mapped_bytes >= size);
            entry.mapped_bytes -= size;
            self.cleanup_uid(uid);
        }
        assert!(self.client_mapped_bytes <= self.total_mapped_bytes);
    }

    pub(crate) fn prune_submits(&mut self) {
        self.client_in_flight.retain(|f| !f.is_signaled());
        self.compositor_in_flight.retain(|f| !f.is_signaled());
        self.by_uid.retain(|_, usage| {
            usage.in_flight.retain(|f| !f.is_signaled());
            !usage.is_empty()
        });
    }

    pub(crate) fn submit_blocking_fences(
        &mut self,
        bucket: QuotaBucket,
        handle_client_in_flight: &mut Vec<Arc<FenceLeaf>>,
    ) -> Vec<Arc<FenceLeaf>> {
        handle_client_in_flight.retain(|f| !f.is_signaled());
        self.prune_submits();
        let QuotaBucket::Client(uid) = bucket else {
            return Vec::new();
        };
        if handle_client_in_flight.len() >= MAX_IN_FLIGHT_SUBMITS_PER_HANDLE {
            return handle_client_in_flight.clone();
        }
        if let Some(entry) = self.by_uid.get(&uid) {
            if entry.in_flight.len() >= MAX_IN_FLIGHT_SUBMITS_PER_UID {
                return entry.in_flight.clone();
            }
        }
        if self.client_in_flight.len() >= SHARED_IN_FLIGHT_LIMIT {
            return self.client_in_flight.clone();
        }
        Vec::new()
    }

    pub(crate) fn record_submit(
        &mut self,
        bucket: QuotaBucket,
        handle_client_in_flight: &mut Vec<Arc<FenceLeaf>>,
        leaf: Arc<FenceLeaf>,
    ) {
        match bucket {
            QuotaBucket::Compositor => {
                self.compositor_in_flight.push(leaf);
            }
            QuotaBucket::Client(uid) => {
                handle_client_in_flight.push(leaf.clone());
                assert!(handle_client_in_flight.len() <= MAX_IN_FLIGHT_SUBMITS_PER_HANDLE);
                let entry = self.by_uid.entry(uid).or_default();
                entry.in_flight.push(leaf.clone());
                assert!(entry.in_flight.len() <= MAX_IN_FLIGHT_SUBMITS_PER_UID);
                self.client_in_flight.push(leaf);
                assert!(self.client_in_flight.len() <= SHARED_IN_FLIGHT_LIMIT);
            }
        }
    }
}
