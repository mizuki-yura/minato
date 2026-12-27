// memory.rs
// 台本の値が使うメモリの上限
//
// メモリが足りなくなるとアロケータがプロセスごと落とすので、catch_unwindでは
// 守れず、SSPも巻き添えになる。配布するDLLは32ビットで、SSPと合わせて2GBほどしか
// 使えない。値の長さを個別に見ても、大きな値を何個もためる台本は防げないため、
// 湊が確保したメモリの総量を数える。

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

/// 台本の読み込みが終わった時点から、増やしてよい量（バイト）。
pub const MAX_GROWTH: usize = 64 * 1024 * 1024;

static LIVE: AtomicUsize = AtomicUsize::new(0);

/// 確保中のバイト数を数えるだけのアロケータ。
struct Counting;

// SAFETY: 確保と解放はすべてSystemにそのまま任せ、成功した分のサイズを数えるだけ。
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() { LIVE.fetch_add(l.size(), Ordering::Relaxed); }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = System.alloc_zeroed(l);
        if !p.is_null() { LIVE.fetch_add(l.size(), Ordering::Relaxed); }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l);
        LIVE.fetch_sub(l.size(), Ordering::Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new_size: usize) -> *mut u8 {
        let q = System.realloc(p, l, new_size);
        if !q.is_null() {
            LIVE.fetch_add(new_size, Ordering::Relaxed);
            LIVE.fetch_sub(l.size(), Ordering::Relaxed);
        }
        q
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

pub struct MemoryLimit {
    ceiling: usize,
}

impl Default for MemoryLimit {
    fn default() -> Self {
        Self { ceiling: LIVE.load(Ordering::Relaxed).saturating_add(MAX_GROWTH) }
    }
}

impl MemoryLimit {
    /// 今の使用量を基準にし直す。台本とセーブデータの読み込みが終わったら呼ぶ。
    pub fn rebase(&mut self) {
        *self = Self::default();
    }

    /// あと何バイト使えるか。0なら上限に達している。
    pub fn room(&self) -> usize {
        self.ceiling.saturating_sub(LIVE.load(Ordering::Relaxed))
    }
}
