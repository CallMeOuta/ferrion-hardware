// SPDX-License-Identifier: GPL-2.0-only
use std::sync::atomic::{fence, AtomicU32, Ordering};

pub(crate) const MAX_SPIN_ATTEMPTS: usize = 100;
pub(crate) const PIPE_DRAIN_BUF_BYTES: usize = 256;
pub(crate) const MAX_PIPE_DRAIN_READS: usize = 256;
pub(crate) const WAITING_BIT: u32 = 1 << 31;
pub(crate) const INDEX_MASK: u32 = !WAITING_BIT;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PopOutcome<T> {
    Item(T),
    Empty,
    Broken,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WakeState {
    Active { idle_spins: usize },
    Waiting { head_index: u32 },
    Stopped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StepAction {
    Dispatch,
    Spin,
    Wait,
    Stop,
}

pub(crate) trait WakeRingConsumer<T> {
    fn try_pop_item(&mut self) -> PopOutcome<T>;
    fn head_atomic(&self) -> &AtomicU32;
    fn cached_head_index(&self) -> u32;
    fn drain_wake_pipe(&mut self);
}

pub(crate) struct WorkerWakeMachine<C> {
    consumer: C,
    state: WakeState,
    max_spin_attempts: usize,
}

impl<C> WorkerWakeMachine<C> {
    pub(crate) fn new<T>(consumer: C, max_spin_attempts: usize) -> Self
    where
        C: WakeRingConsumer<T>,
    {
        assert!(max_spin_attempts > 0);
        assert!(consumer.head_atomic().load(Ordering::Acquire) & WAITING_BIT == 0);
        Self {
            consumer,
            state: WakeState::Active { idle_spins: 0 },
            max_spin_attempts,
        }
    }

    pub(crate) fn step<T>(&mut self, batch: &mut Vec<T>, batch_limit: usize) -> StepAction
    where
        C: WakeRingConsumer<T>,
    {
        assert!(batch_limit > 0);
        match self.state {
            WakeState::Active { idle_spins } => {
                assert!(self.consumer.head_atomic().load(Ordering::Acquire) & WAITING_BIT == 0);
                match self.consumer.try_pop_item() {
                    PopOutcome::Item(req) => {
                        self.fill_batch(req, batch, batch_limit);
                        StepAction::Dispatch
                    }
                    PopOutcome::Empty => {
                        if idle_spins + 1 < self.max_spin_attempts {
                            self.state = WakeState::Active {
                                idle_spins: idle_spins + 1,
                            };
                            StepAction::Spin
                        } else {
                            self.arm_wait(batch, batch_limit)
                        }
                    }
                    PopOutcome::Broken => {
                        self.stop_clear_wait();
                        StepAction::Stop
                    }
                }
            }
            WakeState::Waiting { .. } => {
                panic!("ring worker stepped while waiting for wake event");
            }
            WakeState::Stopped => {
                assert!(self.consumer.head_atomic().load(Ordering::Acquire) & WAITING_BIT == 0);
                StepAction::Stop
            }
        }
    }

    pub(crate) fn on_wake<T>(&mut self)
    where
        C: WakeRingConsumer<T>,
    {
        let WakeState::Waiting { head_index } = self.state else {
            panic!("ring worker wake outside Waiting state");
        };
        assert!(self.consumer.head_atomic().load(Ordering::Acquire) == (head_index | WAITING_BIT));
        self.consumer.drain_wake_pipe();
        self.consumer
            .head_atomic()
            .store(head_index, Ordering::Release);
        assert!(self.consumer.head_atomic().load(Ordering::Acquire) & WAITING_BIT == 0);
        self.state = WakeState::Active { idle_spins: 0 };
    }

    fn arm_wait<T>(&mut self, batch: &mut Vec<T>, batch_limit: usize) -> StepAction
    where
        C: WakeRingConsumer<T>,
    {
        self.consumer.drain_wake_pipe();
        let head_index = self.consumer.cached_head_index() & INDEX_MASK;
        self.consumer
            .head_atomic()
            .store(head_index | WAITING_BIT, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        match self.consumer.try_pop_item() {
            PopOutcome::Item(req) => {
                assert!(self.consumer.head_atomic().load(Ordering::Acquire) & WAITING_BIT == 0);
                self.consumer.drain_wake_pipe();
                self.fill_batch(req, batch, batch_limit);
                StepAction::Dispatch
            }
            PopOutcome::Empty => {
                assert!(
                    self.consumer.head_atomic().load(Ordering::Acquire)
                        == (head_index | WAITING_BIT)
                );
                self.state = WakeState::Waiting { head_index };
                StepAction::Wait
            }
            PopOutcome::Broken => {
                self.consumer
                    .head_atomic()
                    .store(head_index, Ordering::Release);
                assert!(self.consumer.head_atomic().load(Ordering::Acquire) & WAITING_BIT == 0);
                self.state = WakeState::Stopped;
                StepAction::Stop
            }
        }
    }

    fn fill_batch<T>(&mut self, first: T, batch: &mut Vec<T>, batch_limit: usize)
    where
        C: WakeRingConsumer<T>,
    {
        batch.push(first);
        let mut broken = false;
        while batch.len() < batch_limit {
            match self.consumer.try_pop_item() {
                PopOutcome::Item(req) => batch.push(req),
                PopOutcome::Empty => break,
                PopOutcome::Broken => {
                    broken = true;
                    break;
                }
            }
        }
        if broken {
            self.stop_clear_wait();
        } else {
            self.state = WakeState::Active { idle_spins: 0 };
        }
    }

    fn stop_clear_wait<T>(&mut self)
    where
        C: WakeRingConsumer<T>,
    {
        let head_index = self.consumer.cached_head_index() & INDEX_MASK;
        self.consumer
            .head_atomic()
            .store(head_index, Ordering::Release);
        assert!(self.consumer.head_atomic().load(Ordering::Acquire) & WAITING_BIT == 0);
        self.state = WakeState::Stopped;
    }
}
