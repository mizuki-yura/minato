// save.rs
// save.json の書き出し（終了時の保存・自動保存・save_now() で共通）

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::codegen::Value;
use crate::json;

/// save.jsonに保存するsystem.*の項目。
pub const PERSISTED_SYSTEM_KEYS: &[&str] = &["talk_interval", "talk_jitter", "debug_log"];
pub const SAVE_FILE: &str = "save.json";
pub const PANIC_BAK: &str = "save.json.panic.bak";
pub const PANIC_BAK_NOTIFIED: &str = "save.json.panic.bak.notified";
pub const CORRUPT_BAK: &str = "save.json.corrupt.bak";

/// 1イベント中にsave_now()で実際に書き込める回数の上限。
/// STATEのMutexを保持したままディスクへ書くので、ループの中で呼ばれても
/// SSP全体を長く止めないようにする。
const MAX_SAVES_PER_EVENT: usize = 10;

/// 自動保存の間隔の上限（30日）。Instantの加算があふれないようにする。
const MAX_AUTOSAVE_SECS: u64 = 60 * 60 * 24 * 30;

/// このロード期間中に一度でもパニックが起きたか。
/// requestはcatch_unwindでパニックを握り潰すため、パニック後も
/// 通常どおりリクエスト処理が続き、中途半端なcodegen状態のまま
/// save.jsonが上書きされうる。保存自体は続けるが
/// （パニック後の正常な変更まで捨てるほうが損失が大きい）、
/// 上書き前の内容を.bakに退避してユーザーが手で戻せるようにする。
static PANICKED: AtomicBool = AtomicBool::new(false);

/// パニック後の退避をもう済ませたか。
/// 自動保存で何度も保存するので、毎回退避し直すと、2回目で
/// パニック前の内容が失われる。退避は1回のロードにつき1度だけにする。
static PANIC_BACKED_UP: AtomicBool = AtomicBool::new(false);

/// パニックが起きたことを記録する。
pub fn mark_panicked() {
    PANICKED.store(true, Ordering::Relaxed);
}

/// 新しいロード期間の開始。前回のパニック記録を引き継がない。
pub fn reset_panic_state() {
    PANICKED.store(false, Ordering::Relaxed);
    PANIC_BACKED_UP.store(false, Ordering::Relaxed);
}

/// 終了時・再読み込み時の保存。
///
/// `globals`はCodegen::env.globalsの複製を渡すこと。あえて`&Codegen`ではなく
/// `&HashMap<String, Value>`を受け取るのは、呼び出し元（loadu/unload）がSTATEロックを
/// 保持したままシリアライズ・ファイルI/Oを行わずに済むようにするため。
///
/// これが最後の保存機会なので、パニック退避に失敗しても保存は行う。
pub fn save_globals(globals: &HashMap<String, Value>, dir: &Path) -> Result<(), String> {
    let Some(json) = render(globals)? else { return Ok(()) };
    if let Err(_e) = backup_after_panic(dir) {
        append_log!(format!("panic backup failed: {}", _e));
    }
    write_atomic(&json, dir)
}

/// save.jsonの内容を作る。保存するものがなければNone。
fn render(globals: &HashMap<String, Value>) -> Result<Option<String>, String> {
    let mut json_map: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();

    // save.* を保存
    if let Some(Value::Map(m)) = globals.get("save") {
        let save_json: serde_json::Map<String, serde_json::Value> = m.iter()
            .filter_map(|(k, v)| persisted_json(k, v))
            .collect();
        json_map.insert("save".to_string(), serde_json::Value::Object(save_json));
    }

    // system.* を保存（読み取り専用項目は除く）
    if let Some(Value::Map(m)) = globals.get("system") {
        let system_json: serde_json::Map<String, serde_json::Value> = PERSISTED_SYSTEM_KEYS.iter()
            .filter_map(|key| m.get(*key).and_then(|v| persisted_json(key, v)))
            .collect();
        if !system_json.is_empty() {
            json_map.insert("system".to_string(), serde_json::Value::Object(system_json));
        }
    }

    if json_map.is_empty() { return Ok(None); }
    serde_json::to_string_pretty(&json_map).map(Some).map_err(|e| e.to_string())
}

/// save.jsonに書く1項目をJSONに変換する。入れ子が深すぎる項目は飛ばす。
/// 1項目のせいで保存全体が失敗すると、他の正常なセーブデータまで
/// 失われるため、その項目だけを諦めてログに残す。
fn persisted_json(key: &str, v: &Value) -> Option<(String, serde_json::Value)> {
    match json::value_to_json(v) {
        Ok(j) => Some((key.to_string(), j)),
        Err(_e) => {
            append_log!(format!("save.json: 「{}」を保存しませんでした: {}", key, _e));
            None
        }
    }
}

/// パニック後の最初の保存の前に、今のsave.jsonを退避する。
fn backup_after_panic(dir: &Path) -> Result<(), String> {
    if !PANICKED.load(Ordering::Relaxed) || PANIC_BACKED_UP.load(Ordering::Relaxed) {
        return Ok(());
    }
    let path = dir.join(SAVE_FILE);
    if path.exists() {
        std::fs::copy(&path, dir.join(PANIC_BAK)).map_err(|e| e.to_string())?;
        // 新しいインシデントなので、前回の通知済みマーカーは無効化する
        let _ = std::fs::remove_file(dir.join(PANIC_BAK_NOTIFIED));
        append_log!("panic backup written to save.json.panic.bak");
    }
    // save.jsonが無かったときも済みにする。次にあるのはパニック後に書いた内容で、
    // 退避する意味がない。
    PANIC_BACKED_UP.store(true, Ordering::Relaxed);
    Ok(())
}

/// 一時ファイルに書いてから差し替える。
/// 差し替えの前にsync_allで書き込みの完了を待つ。待たないと、直後に電源が
/// 落ちたとき、名前だけ差し替わって中身が空のsave.jsonが残ることがある。
fn write_atomic(json: &str, dir: &Path) -> Result<(), String> {
    let tmp = dir.join("save.json.tmp");
    let mut f = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
    f.write_all(json.as_bytes()).map_err(|e| e.to_string())?;
    f.sync_all().map_err(|e| e.to_string())?;
    drop(f);
    std::fs::rename(&tmp, dir.join(SAVE_FILE)).map_err(|e| e.to_string())
}

/// 起動中の保存（自動保存とsave_now()）。
///
/// どちらもSTATEのロックを保持したまま書く。ロックの外で書くと、
/// 別スレッドのunloadが先に最新の内容を書いたあとで、古い内容に戻しうる。
#[derive(Default)]
pub struct Saver {
    /// 台本の読み込みが正常に終わるまではfalse。読み込みに失敗した状態や、
    /// トップレベルglobalの評価中（system.*が未確定）に書かないためのガード。
    enabled: bool,
    /// 最後に書いた（または起動時に読んだ）save.jsonの内容。
    last_written: Option<String>,
    writes_in_event: usize,
    /// Noneなら自動保存しない。
    autosave_interval: Option<Duration>,
    next_autosave: Option<Instant>,
}

impl Saver {
    /// 台本の読み込みが終わったら呼ぶ。autosave_secsが0なら自動保存しない。
    pub fn start(&mut self, dir: &Path, autosave_secs: u64, now: Instant) {
        self.enabled = true;
        self.last_written = std::fs::read_to_string(dir.join(SAVE_FILE)).ok();
        self.autosave_interval =
            (autosave_secs > 0).then(|| Duration::from_secs(autosave_secs.min(MAX_AUTOSAVE_SECS)));
        self.next_autosave = self.autosave_interval.map(|i| now + i);
    }

    pub fn reset_for_event(&mut self) {
        self.writes_in_event = 0;
    }

    /// 間隔が過ぎていれば保存する。失敗したら予定を進めず、次の呼び出しで再試行する。
    pub fn autosave(&mut self, globals: &HashMap<String, Value>, dir: &Path, now: Instant) {
        let (Some(interval), Some(next)) = (self.autosave_interval, self.next_autosave) else { return };
        if !self.enabled || now < next { return; }
        let result = self.pending(globals, dir).and_then(|p| match p {
            Some(json) => self.write(json, dir),
            None => Ok(()),
        });
        match result {
            Ok(()) => self.next_autosave = Some(now + interval),
            Err(_e) => append_log!(format!("autosave error: {}", _e)),
        }
    }

    /// save_now()の本体。Errは台本の作者に見せる警告文。
    pub fn save_now(&mut self, globals: &HashMap<String, Value>, dir: &Path) -> Result<(), String> {
        if !self.enabled {
            return Err("save_now() は台本の読み込み中には使えません。保存しませんでした".to_string());
        }
        let failed = |e: String| format!("save_now() で保存できませんでした: {}", e);
        let Some(json) = self.pending(globals, dir).map_err(failed)? else { return Ok(()) };
        if self.writes_in_event >= MAX_SAVES_PER_EVENT {
            return Err(format!(
                "save_now() で保存できるのは1イベントあたり{}回までです。保存しませんでした",
                MAX_SAVES_PER_EVENT
            ));
        }
        self.writes_in_event += 1;
        self.write(json, dir).map_err(failed)
    }

    /// 書く必要があればその内容を返す。前回から変わっていなければNone。
    /// save.jsonが消されていたら、変わっていなくても書き直す。
    fn pending(&self, globals: &HashMap<String, Value>, dir: &Path) -> Result<Option<String>, String> {
        Ok(render(globals)?.filter(|json| {
            self.last_written.as_ref() != Some(json) || !dir.join(SAVE_FILE).exists()
        }))
    }

    /// 終了時の保存と違ってあとで書き直せるので、パニック退避に失敗したら上書きしない。
    fn write(&mut self, json: String, dir: &Path) -> Result<(), String> {
        backup_after_panic(dir)?;
        write_atomic(&json, dir)?;
        self.last_written = Some(json);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TEST_GUARD;
    use indexmap::IndexMap;

    fn globals(n: f64) -> HashMap<String, Value> {
        let mut m = IndexMap::new();
        m.insert("x".to_string(), Value::Number(n));
        HashMap::from([("save".to_string(), Value::Map(m))])
    }

    fn saved(dir: &Path) -> Option<f64> {
        let s = std::fs::read_to_string(dir.join(SAVE_FILE)).ok()?;
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        v["save"]["x"].as_f64()
    }

    fn started(dir: &Path, secs: u64, now: Instant) -> Saver {
        let mut s = Saver::default();
        s.start(dir, secs, now);
        s
    }

    #[test]
    fn autosave_waits_for_interval() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        reset_panic_state();
        let dir = tempfile::tempdir().unwrap();
        let t0 = Instant::now();
        let mut s = started(dir.path(), 300, t0);

        s.autosave(&globals(1.0), dir.path(), t0 + Duration::from_secs(299));
        assert_eq!(saved(dir.path()), None, "間隔の前に書いている");
        s.autosave(&globals(1.0), dir.path(), t0 + Duration::from_secs(300));
        assert_eq!(saved(dir.path()), Some(1.0));
        // 次の間隔が過ぎるまでは書かない
        s.autosave(&globals(2.0), dir.path(), t0 + Duration::from_secs(599));
        assert_eq!(saved(dir.path()), Some(1.0));
        s.autosave(&globals(2.0), dir.path(), t0 + Duration::from_secs(600));
        assert_eq!(saved(dir.path()), Some(2.0));
    }

    #[test]
    fn autosave_zero_is_disabled_and_huge_does_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let t0 = Instant::now();
        let mut s = started(dir.path(), 0, t0);
        s.autosave(&globals(1.0), dir.path(), t0 + Duration::from_secs(100_000));
        assert_eq!(saved(dir.path()), None);
        started(dir.path(), u64::MAX, t0);
    }

    #[test]
    fn autosave_retries_after_failure() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        reset_panic_state();
        let dir = tempfile::tempdir().unwrap();
        let t0 = Instant::now();
        let mut s = started(dir.path(), 300, t0);
        // 一時ファイルの名前をフォルダでふさいで失敗させる
        let blocker = dir.path().join("save.json.tmp");
        std::fs::create_dir(&blocker).unwrap();
        s.autosave(&globals(1.0), dir.path(), t0 + Duration::from_secs(300));
        assert_eq!(saved(dir.path()), None);
        std::fs::remove_dir(&blocker).unwrap();
        s.autosave(&globals(1.0), dir.path(), t0 + Duration::from_secs(360));
        assert_eq!(saved(dir.path()), Some(1.0), "次の機会に再試行していない");
    }

    #[test]
    fn unchanged_data_is_not_rewritten() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        reset_panic_state();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SAVE_FILE);
        save_globals(&globals(1.0), dir.path()).unwrap();
        let mut s = started(dir.path(), 300, Instant::now());

        // 書いたら消える目印を置いて、書き込みの有無を見分ける
        std::fs::write(&path, "marker").unwrap();
        s.save_now(&globals(1.0), dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "marker", "変更がないのに書いている");
        s.save_now(&globals(2.0), dir.path()).unwrap();
        assert_eq!(saved(dir.path()), Some(2.0));
        // ファイルが消えていたら、変更がなくても書き直す
        std::fs::remove_file(&path).unwrap();
        s.save_now(&globals(2.0), dir.path()).unwrap();
        assert_eq!(saved(dir.path()), Some(2.0));
    }

    #[test]
    fn panic_backup_keeps_first_content() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        reset_panic_state();
        let dir = tempfile::tempdir().unwrap();
        save_globals(&globals(1.0), dir.path()).unwrap();
        let mut s = started(dir.path(), 300, Instant::now());

        mark_panicked();
        s.save_now(&globals(2.0), dir.path()).unwrap();
        mark_panicked(); // 2度目のパニックでも、最初の退避を守る
        s.save_now(&globals(3.0), dir.path()).unwrap();
        save_globals(&globals(4.0), dir.path()).unwrap();

        let bak = std::fs::read_to_string(dir.path().join(PANIC_BAK)).unwrap();
        let v: serde_json::Value = serde_json::from_str(&bak).unwrap();
        assert_eq!(v["save"]["x"].as_f64(), Some(1.0), "パニック前の内容が失われた");
        assert_eq!(saved(dir.path()), Some(4.0));
        reset_panic_state();
    }

    #[test]
    fn failed_panic_backup_blocks_only_running_saves() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        reset_panic_state();
        let dir = tempfile::tempdir().unwrap();
        save_globals(&globals(1.0), dir.path()).unwrap();
        let mut s = started(dir.path(), 300, Instant::now());
        std::fs::create_dir(dir.path().join(PANIC_BAK)).unwrap(); // 退避を失敗させる

        mark_panicked();
        assert!(s.save_now(&globals(2.0), dir.path()).is_err());
        assert_eq!(saved(dir.path()), Some(1.0), "退避できないのに上書きした");
        // 終了時は最後の機会なので書く
        save_globals(&globals(3.0), dir.path()).unwrap();
        assert_eq!(saved(dir.path()), Some(3.0));
        reset_panic_state();
    }
}
