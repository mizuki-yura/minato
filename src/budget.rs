// budget.rs
// 1イベントの処理量の上限（ループの周回と、関数・トークの呼び出しで共通）と、
// 上限を超えて打ち切ったことの記録

use std::time::{Duration, Instant};

/// 1イベントで数える、ループの周回と関数・トークの呼び出しの合計。
/// ループごとに数えると、入れ子にしたときの合計が掛け算で増えてしまう。
/// 呼び出しも数えるのは、自分を2回呼ぶ関数のように、ループがなくても
/// 深さの上限（約100）までに回数が倍々で増える台本があるため。
pub const MAX_STEPS: usize = 1_000_000;

/// 1イベントの処理時間。文字列の追記やpushは毎回全体をコピーするので、
/// 回数が上限の内側でも何分もかかることがある。
pub const MAX_TIME: Duration = Duration::from_secs(10);

/// ループの中でセリフを出し続けたときに、SSPへ巨大な応答を返さないための上限（バイト）。
pub const MAX_OUTPUT: usize = 256 * 1024;

pub struct Budget {
    pub max_steps: usize,
    pub max_time: Duration,
    steps: usize,
    started: Instant,
    /// このイベントで超えた上限。空でなければ、ループも呼び出しも進めない。
    stopped: Vec<Reason>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reason {
    Steps,
    Output,
    Time,
    /// 台本の値が使うメモリ（memory::MAX_GROWTH）
    Memory,
    /// 配列・マップの入れ子（json::MAX_DEPTH）
    Depth,
}

/// 消費した結果。
#[derive(Debug, PartialEq)]
pub enum Step {
    Go,
    /// 上限を超えている。中身は、今回初めて超えたときだけの警告文。
    Stopped(Option<String>),
}

impl Default for Budget {
    fn default() -> Self {
        Self { max_steps: MAX_STEPS, max_time: MAX_TIME, steps: 0, started: Instant::now(), stopped: vec![] }
    }
}

impl Budget {
    /// イベントの開始時に呼ぶ。
    pub fn reset(&mut self) {
        self.steps = 0;
        self.started = Instant::now();
        self.stopped.clear();
    }

    /// 1回分を消費する。external_waitは、SAORIとSSPの応答を待っていた時間で、
    /// 台本の処理時間には含めない。output_lenは、今ためている出力のバイト数。
    pub fn step(&mut self, external_wait: Duration, output_len: usize) -> Step {
        if !self.stopped.is_empty() { return Step::Stopped(None); }
        self.steps += 1;
        let reason = if self.steps > self.max_steps {
            Reason::Steps
        } else if output_len > MAX_OUTPUT {
            Reason::Output
        } else if self.started.elapsed().saturating_sub(external_wait) > self.max_time {
            Reason::Time
        } else {
            return Step::Go;
        };
        Step::Stopped(self.stop(reason))
    }

    /// 打ち切ったことを記録する。同じ理由では1イベントに1回だけ、台本の作者に見せる警告文を返す。
    pub fn stop(&mut self, reason: Reason) -> Option<String> {
        if self.stopped.contains(&reason) { return None; }
        self.stopped.push(reason);
        let looping = "残りのループと呼び出しを打ち切りました。無限ループになっていないか確認してください";
        Some(match reason {
            Reason::Steps => format!("処理の回数がループ上限（1イベントの合計で{}回）に達したため、{}", self.max_steps, looping),
            Reason::Output => format!("出力の長さがループ上限（1イベントあたり{}KB）を超えたため、{}", MAX_OUTPUT / 1024, looping),
            Reason::Time => format!("処理時間がループ上限（1イベントあたり{}秒）を超えたため、{}", self.max_time.as_secs(), looping),
            Reason::Memory => format!(
                "台本の値が使うメモリが上限（{}MB）を超えるため、変数を元の値のままにして、残りのループと呼び出しを打ち切りました。値が増え続けていないか確認してください",
                crate::memory::MAX_GROWTH / 1024 / 1024
            ),
            Reason::Depth => format!(
                "配列やマップの入れ子が上限（{}段）を超えるため、変数を元の値のままにして、残りのループと呼び出しを打ち切りました。自分自身を中に入れ続けていないか確認してください",
                crate::json::MAX_DEPTH
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_after_max_steps_and_warns_once() {
        let mut b = Budget { max_steps: 3, ..Default::default() };
        for _ in 0..3 { assert_eq!(b.step(Duration::ZERO, 0), Step::Go); }
        assert!(matches!(b.step(Duration::ZERO, 0), Step::Stopped(Some(m)) if m.contains("合計で3回")));
        assert_eq!(b.step(Duration::ZERO, 0), Step::Stopped(None));
        b.reset();
        assert_eq!(b.step(Duration::ZERO, 0), Step::Go);
    }

    #[test]
    fn external_wait_is_not_counted_as_time() {
        let mut b = Budget { max_time: Duration::from_millis(5), ..Default::default() };
        std::thread::sleep(Duration::from_millis(30));
        // 待ち時間だったとみなせば続き、そうでなければ止まる
        assert_eq!(b.step(Duration::from_secs(60), 0), Step::Go);
        assert!(matches!(b.step(Duration::ZERO, 0), Step::Stopped(Some(m)) if m.contains("処理時間")));
    }

    #[test]
    fn stops_on_huge_output() {
        let mut b = Budget::default();
        assert_eq!(b.step(Duration::ZERO, MAX_OUTPUT), Step::Go);
        assert!(matches!(b.step(Duration::ZERO, MAX_OUTPUT + 1), Step::Stopped(Some(m)) if m.contains("256KB")));
    }
}
