use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::constants::{JCE_COOLDOWN_SEC, JCE_MIN_PACING_SEC};

/// JCE 签名请求门控（Python 20261125 的 `JceSignGate`）：
/// - 单飞（同一时刻只有一个 JCE 请求在飞）
/// - 前台优先（waiter 按 (is_foreground, seq) 取最优）
/// - 最小间隔 0.75s、成功/限流后冷却 10.25s
/// - 客户端断开即取消等待（tokio future drop 语义，等价于 Python 的 cancel_check）
///
/// Python 用 `threading.Condition` + 0.2s 轮询；这里同样用 200ms 轮询循环，
/// 等待中的 future 被 drop 时由 `JceGatePermit::drop` 清理 waiter 状态。
struct GateInner {
    in_flight: bool,
    last_request_at: f64,
    last_success_at: f64,
    seq_counter: u64,
    waiters: HashMap<u64, bool>, // seq -> is_foreground
}

pub struct JceSignGate {
    inner: Arc<Mutex<GateInner>>,
    epoch: Instant,
}

fn mono(epoch: Instant) -> f64 {
    epoch.elapsed().as_secs_f64()
}

impl JceSignGate {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(GateInner {
                in_flight: false,
                last_request_at: 0.0,
                last_success_at: 0.0,
                seq_counter: 0,
                waiters: HashMap::new(),
            })),
            epoch: Instant::now(),
        }
    }

    pub fn cooldown_remaining(&self) -> f64 {
        let g = self.inner.lock();
        cooldown_remaining_locked(&g, mono(self.epoch))
    }

    /// 对齐 Python：35005 限流时直接重置 last_success_at（重新开始冷却）。
    pub fn note_success_now(&self) {
        let mut g = self.inner.lock();
        g.last_success_at = mono(self.epoch);
    }

    fn ready_delay(&self, g: &GateInner, now: f64) -> f64 {
        let cd = cooldown_remaining_locked(g, now);
        let pace = if g.last_request_at <= 0.0 {
            0.0
        } else {
            (JCE_MIN_PACING_SEC - (now - g.last_request_at)).max(0.0)
        };
        cd.max(pace)
    }

    fn pick_best(&self, g: &GateInner) -> Option<u64> {
        g.waiters
            .iter()
            .max_by_key(|(seq, fg)| ((**fg) as u8, **seq))
            .map(|(seq, _)| *seq)
    }

    /// 获取发送许可。等待期间调用方 future 被 drop 时，permit 的 Drop 会清理 waiter。
    /// permit 是 `'static`（持有 Arc），可跨 `tokio::spawn` 移动。
    pub async fn acquire(&self, is_foreground: bool) -> JceGatePermit {
        let seq = {
            let mut g = self.inner.lock();
            g.seq_counter += 1;
            let seq = g.seq_counter;
            g.waiters.insert(seq, is_foreground);
            seq
        };
        let permit = JceGatePermit {
            inner: self.inner.clone(),
            epoch: self.epoch,
            seq,
            released: false,
        };
        loop {
            {
                let mut g = self.inner.lock();
                let now = mono(self.epoch);
                let delay = self.ready_delay(&g, now);
                let best = self.pick_best(&g);
                if !g.in_flight && delay <= 0.0 && best == Some(seq) {
                    g.waiters.remove(&seq);
                    g.in_flight = true;
                    return permit;
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// 保持 in_flight 休眠（35005 限流退避）。future 被 drop 时自动让出。
    pub async fn sleep_in_flight(&self, seconds: f64) {
        let deadline = mono(self.epoch) + seconds.max(0.0);
        loop {
            let now = mono(self.epoch);
            let rem = deadline - now;
            if rem <= 0.0 {
                return;
            }
            tokio::time::sleep(Duration::from_secs_f64(rem.min(0.2))).await;
        }
    }

    /// 对齐 Python `release(succeeded, rate_limited)`。
    pub fn release(&self, permit: JceGatePermit, succeeded: bool, rate_limited: bool) {
        permit.release_internal(succeeded, rate_limited);
    }

    pub fn stats(&self) -> (bool, usize, i64) {
        let g = self.inner.lock();
        let cooldown_rem_ms = (cooldown_remaining_locked(&g, mono(self.epoch)) * 1000.0).round() as i64;
        (g.in_flight, g.waiters.len(), cooldown_rem_ms)
    }
}

fn cooldown_remaining_locked(g: &GateInner, now: f64) -> f64 {
    if g.last_success_at <= 0.0 {
        return 0.0;
    }
    (JCE_COOLDOWN_SEC - (now - g.last_success_at)).max(0.0)
}

pub struct JceGatePermit {
    inner: Arc<Mutex<GateInner>>,
    epoch: Instant,
    seq: u64,
    released: bool,
}

impl JceGatePermit {
    fn release_internal(mut self, succeeded: bool, rate_limited: bool) {
        if self.released {
            return;
        }
        self.released = true;
        let mut g = self.inner.lock();
        let now = mono(self.epoch);
        g.last_request_at = now;
        if succeeded || rate_limited {
            g.last_success_at = now;
        }
        g.in_flight = false;
        // 已取消（future drop）的 waiter 由各自 permit 的 Drop 清理
        g.waiters.remove(&self.seq);
    }
}

impl Drop for JceGatePermit {
    fn drop(&mut self) {
        if !self.released {
            // 未显式 release：视为失败结束，但仍更新 last_request_at 并释放 in_flight
            let mut g = self.inner.lock();
            let now = mono(self.epoch);
            g.last_request_at = now;
            g.in_flight = false;
            g.waiters.remove(&self.seq);
        }
    }
}

static GATE: OnceLock<JceSignGate> = OnceLock::new();

pub fn global_jce_gate() -> &'static JceSignGate {
    GATE.get_or_init(JceSignGate::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_shape() {
        let gate = JceSignGate::new();
        let (in_flight, waiting, cd) = gate.stats();
        assert!(!in_flight);
        assert_eq!(waiting, 0);
        assert_eq!(cd, 0);
    }

    #[tokio::test]
    async fn acquire_release_roundtrip() {
        let gate = JceSignGate::new();
        {
            let p = gate.acquire(true).await;
            let (in_flight, _, _) = gate.stats();
            assert!(in_flight);
            gate.release(p, true, false);
        }
        let (in_flight, waiting, cd) = gate.stats();
        assert!(!in_flight);
        assert_eq!(waiting, 0);
        // 成功后进入冷却
        assert!(cd > 0);
    }

    #[tokio::test]
    async fn foreground_priority() {
        let gate = std::sync::Arc::new(JceSignGate::new());
        let p1 = gate.acquire(false).await;
        let g2 = gate.clone();
        let h1 = tokio::spawn(async move { g2.acquire(false).await });
        let g3 = gate.clone();
        let h2 = tokio::spawn(async move { g3.acquire(true).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        gate.release(p1, false, false);
        // 等 pacing（0.75s）过后：前台 waiter 必然先获得许可，后台 waiter 继续等待
        tokio::time::sleep(Duration::from_millis(1600)).await;
        assert!(h2.is_finished(), "foreground waiter should be granted first");
        assert!(!h1.is_finished(), "background waiter should still be waiting");
        let (in_flight, _, _) = gate.stats();
        assert!(in_flight);
    }

    #[test]
    fn note_success_starts_cooldown() {
        let gate = JceSignGate::new();
        assert_eq!(gate.cooldown_remaining(), 0.0);
        gate.note_success_now();
        assert!(gate.cooldown_remaining() > 0.0);
    }
}
