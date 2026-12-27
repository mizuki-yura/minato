// budget.rs
// 1イベントの処理量の上限（ループの周回と、関数・トークの呼び出しで共通）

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
    /// 一度でも上限を超えたか。以後このイベントではループも呼び出しも進めない。
    stopped: bool,
}

/// 消費した結果。
#[derive(Debug, PartialEq)]
pub enum Step {
    Go,
    /// 今回初めて上限を超えた。中身は、台本の作者に見せる警告文。
    JustStopped(String),
    /// もう止まっている。警告は出し済み。
    Stopped,
}

impl Default for Budget {
    fn default() -> Self {
        Self { max_steps: MAX_STEPS, max_time: MAX_TIME, steps: 0, started: Instant::now(), stopped: false }
    }
}

impl Budget {
    /// イベントの開始時に呼ぶ。
    pub fn reset(&mut self) {
        self.steps = 0;
        self.started = Instant::now();
        self.stopped = false;
    }

    /// 1回分を消費する。external_waitは、SAORIとSSPの応答を待っていた時間で、
    /// 台本の処理時間には含めない。output_lenは、今ためている出力のバイト数。
    pub fn step(&mut self, external_wait: Duration, output_len: usize) -> Step {
        if self.stopped { return Step::Stopped; }
        self.steps += 1;
        let reason = if self.steps > self.max_steps {
            format!("処理の回数がループ上限（1イベントの合計で{}回）に達した", self.max_steps)
        } else if output_len > MAX_OUTPUT {
            format!("出力の長さがループ上限（1イベントあたり{}KB）を超えた", MAX_OUTPUT / 1024)
        } else if self.started.elapsed().saturating_sub(external_wait) > self.max_time {
            format!("処理時間がループ上限（1イベントあたり{}秒）を超えた", self.max_time.as_secs())
        } else {
            return Step::Go;
        };
        self.stopped = true;
        Step::JustStopped(format!(
            "{}ため、残りのループと呼び出しを打ち切りました。無限ループになっていないか確認してください", reason
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_after_max_steps_and_warns_once() {
        let mut b = Budget { max_steps: 3, ..Default::default() };
        for _ in 0..3 { assert_eq!(b.step(Duration::ZERO, 0), Step::Go); }
        assert!(matches!(b.step(Duration::ZERO, 0), Step::JustStopped(m) if m.contains("合計で3回")));
        assert_eq!(b.step(Duration::ZERO, 0), Step::Stopped);
        b.reset();
        assert_eq!(b.step(Duration::ZERO, 0), Step::Go);
    }

    #[test]
    fn external_wait_is_not_counted_as_time() {
        let mut b = Budget { max_time: Duration::from_millis(5), ..Default::default() };
        std::thread::sleep(Duration::from_millis(30));
        // 待ち時間だったとみなせば続き、そうでなければ止まる
        assert_eq!(b.step(Duration::from_secs(60), 0), Step::Go);
        assert!(matches!(b.step(Duration::ZERO, 0), Step::JustStopped(m) if m.contains("処理時間")));
    }

    #[test]
    fn stops_on_huge_output() {
        let mut b = Budget::default();
        assert_eq!(b.step(Duration::ZERO, MAX_OUTPUT), Step::Go);
        assert!(matches!(b.step(Duration::ZERO, MAX_OUTPUT + 1), Step::JustStopped(m) if m.contains("256KB")));
    }
}
