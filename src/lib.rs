// lib.rs
// SSPとのDLL連携
#[macro_use]
mod log;
mod sstp;
// SSPなしで動くCLI構文チェッカー（src/bin/minato_check.rs）から使うためpub
pub mod parser;
mod codegen;
mod json;
mod config;
mod runtime;
mod saori;
mod save;
mod budget;
mod memory;
pub mod analyzer;
pub mod diagnostic;
// CLI・GUIチェッカー共通の読み込み〜解析処理
pub mod checker;

use std::collections::{HashMap, HashSet};
use std::ffi::c_long;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, Duration};
use once_cell::sync::Lazy;
use indexmap::IndexMap;
use codegen::Codegen;

use crate::codegen::Value;
use config::Config;
use parser::{load_program, Talk, LoadError, Stmt, Spanned};

use winapi::um::winbase::{GlobalAlloc, GlobalFree, GMEM_FIXED};
use winapi::shared::minwindef::HGLOBAL;
use crate::analyzer::Analyzer;
use crate::diagnostic::{Diagnostic, Level, render_legacy, render_header, render_balloon_list, sort_diagnostics};

use std::sync::atomic::{AtomicBool, Ordering};
use crate::save::{save_globals, CORRUPT_BAK, PANIC_BAK, PANIC_BAK_NOTIFIED, PERSISTED_SYSTEM_KEYS};


static DEBUG_LOG: AtomicBool = AtomicBool::new(false);

/// SSPへの応答をUTF-8で返すか（falseならShift_JIS）。config.tomlの
/// [settings] encoding で決まる。ロード前やconfig.tomlが読めないときはUTF-8。
static RESPONSE_UTF8: AtomicBool = AtomicBool::new(true);

// ── グローバル状態 ────────────────────────────────────────


struct ManatoState {
    codegen: Codegen,
    talks: HashMap<String, Vec<Talk>>,
    ghost_dir: PathBuf,
    next_talk_time: Instant,
    /// ロードを止めた診断（構文エラー・preprocessエラー・静的解析のerror）。並び替え済み。
    parse_error: Option<Vec<Diagnostic>>,
    /// 台本のロードに失敗した状態か。parse_errorはOnBootで一度だけ返すため
    /// takeされて消えるが、こちらは消えない。save.jsonの上書きガードに使う。
    /// この状態のcodegenはglobalsを読み込んでいないので、保存すると
    /// ユーザーのセーブデータが空で潰れる。
    load_failed: bool,
    /// トップレベルglobal評価時に出たエラー。最初のイベント応答で一度だけ返す。
    init_errors: Vec<(String, String)>,
    talk_interval_secs: u64,
    talk_jitter_secs: u64,
    hwnd: u64,
      status_raw: String,
}


static STATE: Lazy<Mutex<Option<ManatoState>>> = Lazy::new(|| Mutex::new(None));

static LOG_DIR: Lazy<Mutex<PathBuf>> = Lazy::new(|| Mutex::new(PathBuf::new()));
use encoding_rs::SHIFT_JIS;


/// SSPからFFI境界で渡される長さ(c_long、符号あり)をusizeへ安全に変換する。
/// 負値をそのまま`as usize`すると巨大な値になり、`from_raw_parts`で
/// 範囲外メモリ読み取りにつながる。SSPは通常正しい値を渡すが、
/// 呼び出し元の実装バグ等に対する防御として下限0にクランプする。
fn safe_len(len: c_long) -> usize {
    len.max(0) as usize
}

/// リクエストのCharsetヘッダが UTF-8 か。ヘッダ部はASCIIなので、
/// デコードする前にバイト列のまま探せる。ヘッダが無ければShift_JISとみなす。
fn request_is_utf8(bytes: &[u8]) -> bool {
    bytes
        .split(|&b| b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
        .take_while(|l| !l.is_empty())
        .filter_map(|l| {
            let colon = l.iter().position(|&b| b == b':')?;
            let (name, value) = (&l[..colon], &l[colon + 1..]);
            name.eq_ignore_ascii_case(b"Charset").then_some(value)
        })
        .any(|v| {
            let v = v.trim_ascii();
            v.eq_ignore_ascii_case(b"UTF-8") || v.eq_ignore_ascii_case(b"UTF8")
        })
}

/// 応答にCharsetヘッダを付けて、その文字コードのバイト列にする。
/// 応答を作る関数はCharsetを書かず、ここで1か所だけで決める。
/// Shift_JISに無い文字は、encoding_rsが `&#数値;` に置き換える。
fn encode_response(response: &str, utf8: bool) -> Vec<u8> {
    let charset = if utf8 { "UTF-8" } else { "Shift_JIS" };
    let response = response.replacen("\r\n", &format!("\r\nCharset: {}\r\n", charset), 1);
    if utf8 {
        response.into_bytes()
    } else {
        SHIFT_JIS.encode(&response).0.into_owned()
    }
}

/// リクエストを、Charsetヘッダに従って文字列にする。
fn decode_request(bytes: &[u8]) -> String {
    if request_is_utf8(bytes) {
        String::from_utf8_lossy(bytes).into_owned()
    } else {
        SHIFT_JIS.decode(bytes).0.into_owned()
    }
}

// ═══════════════════════════════════════════════════════════
// ② append_log 関数の直後に以下を追加
// ═══════════════════════════════════════════════════════════

// 呼び出し元はSSPで、ポインタの正しさはSSPが保証する。
#[allow(clippy::not_unsafe_ptr_arg_deref)]
#[no_mangle]
pub extern "C" fn loadu(h: HGLOBAL, len: c_long) -> i32 {
    append_log!(format!("loadu start"));
    std::panic::catch_unwind(|| {
        if h.is_null() {
        append_log!(format!("loadu: h is null"));
            return 0;
        }
             {
            // 保存に必要なデータ（globals/ghost_dir）だけロック内で複製し、
            // 実際のシリアライズ・ファイルI/O(save_globals)はSTATEロックを
            // 解放してから行う。低速なディスクやネットワークドライブ上の
            // ゴーストディレクトリ、ウイルススキャン等でI/Oが長引いても、
            // 他スレッドからの load/unload/request がその間ブロックされ
            // 続けないようにするため。
            let mut to_save = None;
            {
                let mut s = lock_state();
                if s.is_some() {
                    // 既存stateがあれば先に保存対象データを複製してから解放
                    if let Some(state) = s.as_ref() {
                        if !state.load_failed {
                            to_save = Some((state.codegen.env.globals.clone(), state.ghost_dir.clone()));
                        }
                    }
                    *s = None;
                    append_log!(format!("loadu: previous state cleared"));
                }
            }
            if let Some((globals, ghost_dir)) = to_save {
                if let Err(_e) = save_globals(&globals, &ghost_dir) {
                    append_log!(format!("save error: {}", _e));
                }
            }
        }
        let dir = unsafe {
            let bytes = std::slice::from_raw_parts(h as *const u8, safe_len(len));
            let s = std::str::from_utf8(bytes).unwrap_or("").trim_end_matches('\0').trim_end_matches('\\').trim_end_matches('/');
            let path = PathBuf::from(s);
            GlobalFree(h);
            path
        };
        append_log!(format!("loadu dir: {:?}", dir));

          match init(&dir) {
            Ok(state) => {
                append_log!(format!("init ok, trying lock"));
                let mut s = lock_state();
                *s = Some(state);
                append_log!(format!("state set ok"));
                1
            }
            Err(_e) => {
                append_log!(format!("init error: {}", _e));
                0
            }
        }
    }).unwrap_or_else(|_| {
        append_log!(format!("loadu: panic in catch_unwind"));
        0
    })
}

// 呼び出し元はSSPで、ポインタの正しさはSSPが保証する。
#[allow(clippy::not_unsafe_ptr_arg_deref)]
#[no_mangle]
pub extern "C" fn load(h: HGLOBAL, len: c_long) -> i32 {
    append_log!(format!("load called"));
    std::panic::catch_unwind(|| {
        if h.is_null() {
            append_log!(format!("load: h is null"));
            return 0;
        }
        // ★ loaduで初期化済みなら何もせずhだけ解放して成功扱いにする
        //   （DLL共通仕様: 「loaduで初期化済の時にloadも呼ばれた場合は無視するのが望ましい」）
        if is_already_initialized() {
            unsafe { GlobalFree(h); }
            append_log!(format!("load: already initialized by loadu, ignoring"));
            return 1;
        }
        let dir = unsafe {
            let bytes = std::slice::from_raw_parts(h as *const u8, safe_len(len));
            let (s, _, _) = SHIFT_JIS.decode(bytes);
            let path = PathBuf::from(s.trim_end_matches('\0').trim_end_matches('\\').trim_end_matches('/'));
            GlobalFree(h);
            path
        };
        append_log!(format!("load dir: {:?}", dir));

         match init(&dir) {
            Ok(state) => {
                append_log!(format!("load: init ok, trying lock"));
                let mut s = lock_state();
                *s = Some(state);
                append_log!(format!("load: state set ok"));
                1
            }
            Err(_e) => {
                append_log!(format!("load: init error: {}", _e));
                0
            }
        }
    }).unwrap_or_else(|_| {
        append_log!(format!("load: panic in catch_unwind"));
        0
    })
}

// unload() から drain ブロックを削除
#[no_mangle]
pub extern "C" fn unload() -> i32 {
    std::panic::catch_unwind(|| {
        // 保存に必要なデータだけロック内で複製し、実際のファイルI/OはSTATE
        // ロックを解放してから行う（loaduと同じ理由。詳細はloaduのコメント参照）。
        let to_save = {
            let mut s = lock_state();
            let data = s.as_ref().and_then(|state| {
                if state.load_failed { None }
                else { Some((state.codegen.env.globals.clone(), state.ghost_dir.clone())) }
            });
            *s = None;
            data
        };
        if let Some((globals, ghost_dir)) = to_save {
            if let Err(_e) = save_globals(&globals, &ghost_dir) {
                append_log!(format!("save error: {}", _e));
            }
        }
        1
    }).unwrap_or(1)
}
// 呼び出し元はSSPで、ポインタの正しさはSSPが保証する。
#[allow(clippy::not_unsafe_ptr_arg_deref)]
#[no_mangle]
pub extern "C" fn request(h: HGLOBAL, len: *mut c_long) -> HGLOBAL {
    append_log!(format!("request called"));
    if h.is_null() {
        append_log!(format!("request: h is null"));
        return std::ptr::null_mut();
    }
    let response = std::panic::catch_unwind(|| {
        // decode_requestは所有型のStringを返すため、hへの借用(bytes)は
        // このクロージャの中で終わる。
        let req_str = unsafe {
            let bytes = std::slice::from_raw_parts(h as *const u8, safe_len(*len));
            decode_request(bytes)
        };
        handle_request(&req_str) // ← GlobalFreeより先に処理を終わらせる
    });

    // hの解放はcatch_unwindの外で1回だけ行う。handle_requestがパニックしても
    // ここに来るため、SSPから受け取ったバッファがリークしない。
    unsafe { GlobalFree(h); }

    let response = response.unwrap_or_else(|e| {
        let _msg = e.downcast_ref::<&str>().copied()
            .or_else(|| e.downcast_ref::<String>().map(|s| s.as_str()))
            .unwrap_or("unknown panic");
        append_log!(format!("request: panic: {}", _msg));
        save::mark_panicked();
        error_response("panic")
    });

    unsafe {
        let encoded = encode_response(&response, RESPONSE_UTF8.load(Ordering::Relaxed));
        let bytes = encoded.as_slice();
        let size = bytes.len() + 1;
        let mem = GlobalAlloc(GMEM_FIXED, size);
        if mem.is_null() {
            // OOM等でメモリ確保に失敗。nullへ書き込むとクラッシュするため、
            // ここで諦めてnullを返す（SSP側は失敗として扱う）。
            append_log!(format!("request: GlobalAlloc failed"));
            *len = 0;
            return std::ptr::null_mut();
        }
        let ptr = mem as *mut u8;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        *ptr.add(bytes.len()) = 0;
        *len = bytes.len() as c_long;
        mem
    }
}

fn load_program_guarded(
    main: &Path,
) -> Result<
    (Vec<Talk>, Vec<(String, Vec<String>, Vec<Spanned<Stmt>>)>, Vec<(Vec<parser::PathSegment>, parser::AssignOp, parser::Expr)>),
    LoadError
> {
    let main = main.to_path_buf();

    let spawned = std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024) // 16MB
        .spawn(move || {
            let mut visited = HashSet::new();
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                load_program(&main, &mut visited)
            }))
        });

    let handle = match spawned {
        Ok(h) => h,
        Err(e) => {
            append_log!(format!("loadu: パーススレッドの起動に失敗しました: {}", e));
            return Err(LoadError::PreprocessError(Diagnostic::error(
                "パース処理を開始できませんでした（システムのリソース不足の可能性があります）。少し待ってから再度お試しください。"
            )));
        }
    };
    let join_result = handle.join();

    match join_result {
        Ok(Ok(parse_result)) => parse_result,
        Ok(Err(_panic)) => {
            append_log!("loadu: parser panicked (caught)");
            Err(LoadError::PreprocessError(Diagnostic::error(
                "パース中に内部エラーが発生しました。トーク定義の「=>」忘れや、構文の記法を確認してください。"
            )))
        }
        Err(_) => {
            append_log!("loadu: parser thread crashed (stack overflow likely)");
            Err(LoadError::PreprocessError(Diagnostic::error(
                "パース中にスタックオーバーフローが発生した可能性があります。スクリプトの記法（特にトーク定義の「=>」やブロックの閉じ忘れ）を確認してください。"
            )))
        }
    }
}

// ── 初期化 ───────────────────────────────────────────────
    
    fn init(dir: &Path) -> Result<ManatoState, String> {
    // 新しいロード期間の開始。前回のパニック記録を引き継がない。
    save::reset_panic_state();

    // LOG_DIR を ghost_dir に設定
    {
        let mut d = lock_log_dir();
        *d = dir.to_path_buf();
    }
    let config_path = dir.join("config.toml");
    append_log!(format!("config path: {:?} exists: {}", config_path, config_path.exists()));

      
    let config = Config::load(&config_path)
        .map_err(|e| format!("config.toml: {}", e))?;
    append_log!(format!("config loaded"));

        DEBUG_LOG.store(config.settings.debug_log, Ordering::Relaxed);
    append_log!(format!("debug_log enabled"));
    RESPONSE_UTF8.store(config.settings.response_is_utf8(), Ordering::Relaxed);
    let mut init_errors: Vec<(String, String)> = Vec::new();
let panic_bak = dir.join(PANIC_BAK);
if panic_bak.exists() && !dir.join(PANIC_BAK_NOTIFIED).exists() {
    init_errors.push((
        "warning".to_string(),
        format!(
            "前回の実行で内部エラーが発生し、save.jsonが不完全な可能性があります。直前の内容は{}に残っています",
            PANIC_BAK
        ),
    ));
    if let Err(_e) = std::fs::write(dir.join(PANIC_BAK_NOTIFIED), b"") {
        append_log!(format!("notified marker write failed: {}", _e));
    }
}
    let main = dir.join("talks").join("main.mnt");
    append_log!(format!("main.mnt: {:?} exists: {}", main, main.exists()));

  
    append_log!(format!("before load_program"));  
// ↓ クローンしてクロージャに渡す
let _main_for_err = main.clone();


// ── lib.rs の init 内、load_program の呼び出し箇所を変更 ─
// 変更後
let (all_talks, all_funcs, all_globals) = match load_program_guarded(&main) {
    Ok(result) => result,

    Err(LoadError::PreprocessError(d)) => {
        let msg = vec![d];
        let state = ManatoState {
            codegen: Codegen::new(config.characters.clone(), HashMap::new(),dir.to_path_buf()) ,
            talks: HashMap::new(),
            ghost_dir: dir.to_path_buf(),
            next_talk_time: next_talk_time(config.settings.talk_interval_secs, config.settings.talk_jitter_secs),
            parse_error: Some(msg),
            load_failed:true,
           init_errors,
            talk_interval_secs: config.settings.talk_interval_secs,
            talk_jitter_secs: config.settings.talk_jitter_secs,
             hwnd: 0,
               status_raw: String::new(),
            
        };
        return Ok(state);
    }
Err(LoadError::ParseError(diags, _err_path)) => {
    let mut msg = diags;
    sort_diagnostics(&mut msg);

    let state = ManatoState {
        codegen: Codegen::new(config.characters.clone(), HashMap::new(), dir.to_path_buf()),
        talks: HashMap::new(),
        ghost_dir: dir.to_path_buf(),
        next_talk_time: next_talk_time(config.settings.talk_interval_secs, config.settings.talk_jitter_secs),
        parse_error: Some(msg),
        load_failed:true,
        init_errors,
        talk_interval_secs: config.settings.talk_interval_secs,
        talk_jitter_secs: config.settings.talk_jitter_secs,
        hwnd: 0,
         status_raw: String::new(),
       
    };
    return Ok(state);
}
};

append_log!(format!("all_talks events: {:?}", all_talks.iter().map(|t| &t.event).collect::<Vec<_>>()));

// func_namesを先に作る（all_funcsをムーブする前に）
let func_names: HashSet<String> = all_funcs.iter()
    .map(|(name, _, _)| name.clone())
    .collect();

// talksのHashMapを作る
let mut talks: HashMap<String, Vec<Talk>> = HashMap::new();
for talk in all_talks {
    talks.entry(talk.event.clone()).or_default().push(talk);
}

// talk_namesを作る
let talk_names: HashSet<String> = talks.keys().cloned().collect();

// 静的チェック（all_funcsをムーブする前に）
let analyze_errors = Analyzer::new(talk_names, func_names)
    .with_global_names(analyzer::top_global_names(&all_globals))
    .analyze(&talks, &all_funcs);

let mut error_only: Vec<Diagnostic> = analyze_errors.iter()
    .filter(|e| e.level == Level::Error)
    .cloned()
    .collect();

if !error_only.is_empty() {
    sort_diagnostics(&mut error_only);
    let msg = error_only;
    // ... return Ok(state) でブロック

    let state = ManatoState {
        codegen: Codegen::new(config.characters.clone(), HashMap::new(), dir.to_path_buf()),
        talks: HashMap::new(),
        ghost_dir: dir.to_path_buf(),
        next_talk_time: next_talk_time(config.settings.talk_interval_secs, config.settings.talk_jitter_secs),
        parse_error: Some(msg),
        load_failed:true,
        init_errors,
        talk_interval_secs: config.settings.talk_interval_secs,
        talk_jitter_secs: config.settings.talk_jitter_secs,
        hwnd: 0,
        status_raw: String::new(),
       
    };
    return Ok(state);
}
           for _e in analyze_errors.iter().filter(|e| e.level == Level::Notice) {
    append_log!(format!("notice: {}", render_legacy(_e)));
}

// ★追加: 静的チェックのwarningは最初のイベント応答で一度だけ返す
let analyze_warnings: Vec<(String, String)> = analyze_errors.iter()
    .filter(|e| e.level == Level::Warning)
    .map(|e| (e.level.as_str().to_string(), render_header(e)))
    .collect();

if let Some(_v) = talks.get("OnMouseDoubleClick") {
append_log!(format!("OnMouseDoubleClick body : {:?}", _v));
}

let characters = config.characters.clone();
let mut codegen = Codegen::new(characters, talks.clone(), dir.to_path_buf());
codegen.auto_newline = config.settings.auto_newline;
// トップレベル関数を登録
for (name, params, body) in all_funcs {
    codegen.env.funcs.insert(name, (params, body));
}

// ① system.* のデフォルトをconfig.tomlの値でまず入れる
//    （この後の load_globals / apply_top_globals は上書きではなくマージする）
let mut system_map: IndexMap<String, Value> = IndexMap::new();
system_map.insert("talk_interval".to_string(), Value::Number(config.settings.talk_interval_secs as f64));
system_map.insert("talk_jitter".to_string(),   Value::Number(config.settings.talk_jitter_secs as f64));
system_map.insert("debug_log".to_string(),     Value::Bool(config.settings.debug_log));
system_map.insert("ghost_dir".to_string(),     Value::Str(dir.to_string_lossy().to_string()));
system_map.insert("version".to_string(),       Value::Str(env!("CARGO_PKG_VERSION").to_string()));
codegen.env.globals.insert("system".to_string(), Value::Map(system_map));
append_log!(format!("system.* defaults initialized"));


// ② save.jsonの永続値をマージ（system.*はフィールド単位マージ、他はそのまま）
let persisted_system = load_globals(&mut codegen, dir)?;
append_log!(format!("globals loaded"));

// ③ 台本トップレベルの global 文を適用（save.*の?=等の初期化パターンのため、
//    load_globalsより後に実行する必要がある）
apply_top_globals(&mut codegen, &all_globals);
append_log!(format!("top-level globals applied"));

// system.*だけは、台本が何を書いていてもsave.jsonの永続値を最終的に勝たせる。
// 台本トップレベルの `global system.talk_interval = ...` が、
// ユーザーが実行中に変更してsave.jsonへ書いた値を毎回上書きしてしまう問題への対処。
if let Some(sys) = persisted_system {
    merge_system_globals(&mut codegen.env.globals, sys);
}

// トップレベルglobalの評価中に出たエラーをここで回収する。
// 放置すると最初のイベント（通常OnBoot）のerrorsに混ざり、
// OnBootのトークが原因であるかのように表示されてしまう。
let top_global_errors: Vec<(String, String)> = codegen.take_errors().into_iter()
  .filter(|(level, _)| level == "error" || level == "warning")
    .map(|(level, msg)| (level, format!("台本トップレベルのglobal文: {}", msg)))
    .collect();
for (_level, _msg) in &top_global_errors {
    append_log!(format!("top-level global error: {}: {}", _level, _msg));
}
   init_errors.extend(analyze_warnings);
init_errors.extend(top_global_errors);
// ④ 最終的なsystem.*の値をglobalsから読み取り、起動時のtalk_interval/jitter/debug_logに反映
let mut talk_interval_secs = config.settings.talk_interval_secs;
let mut talk_jitter_secs = config.settings.talk_jitter_secs;
if let Some(codegen::Value::Map(ref m)) = codegen.env.globals.get("system") {
    if let Some(v) = m.get("talk_interval") {
        talk_interval_secs = v.as_number() as u64;
        append_log!(format!("talk_interval overridden: {}", talk_interval_secs));
    }
    if let Some(v) = m.get("talk_jitter") {
        talk_jitter_secs = v.as_number() as u64;
        append_log!(format!("talk_jitter overridden: {}", talk_jitter_secs));
    }
    if let Some(v) = m.get("debug_log") {
        // 無効にする場合もログに残るよう、切り替える前に書く
        append_log!(format!("debug_log overridden by system.debug_log: {}", v.as_bool()));
        DEBUG_LOG.store(v.as_bool(), Ordering::Relaxed);
    }
}

// 台本とセーブデータの分は、値のメモリの上限に数えない
codegen.env.memory.rebase();
// ここまで来たら台本もsystem.*も確定しているので、起動中の保存を許可する
codegen.saver.start(dir, config.settings.autosave_interval_secs, Instant::now());

Ok(ManatoState {
    codegen,
    talks,
    ghost_dir: dir.to_path_buf(),
    next_talk_time: next_talk_time(talk_interval_secs, talk_jitter_secs),
    parse_error: None,
    load_failed:false,
    init_errors,
    talk_interval_secs,
    talk_jitter_secs,
    hwnd: 0,
     status_raw: String::new(),
})
}

fn apply_top_globals(
    codegen: &mut Codegen,
    globals: &[(Vec<parser::PathSegment>, parser::AssignOp, parser::Expr)],
) {
    for (path, op, expr) in globals {
        let val = codegen.eval_expr_full(expr);
        let resolved = codegen.resolve_path_segments(path);
        if !codegen.can_store(&val, resolved.len()) { continue; }
        for w in codegen.env.set_path_resolved(&resolved, op, val) {
            codegen.errors.push(("warning".to_string(), w));
        }
        append_log!(format!("top-level global applied: {:?} {:?}", resolved, op));
    }
}

// ── リクエスト処理 ────────────────────────────────────────

fn handle_request(req: &str) -> String {
    // HWnd/Statusの反映から本処理まで、1回のロック取得だけで行う。
    // 以前はHWnd用・Status用・本処理用と3回に分けてlock_state()を
    // 呼んでおり、その都度ロックを解放していた。SSPが複数スレッドから
    // 並行してrequestを呼ぶ場合、ブロックの合間に別スレッドの
    // handle_request全体が丸ごと割り込みうるため、あるリクエストの
    // gen_event呼び出しが別リクエスト由来のstate.status_raw（status.talking等
    // の判定に使う）やstate.hwndを読んでしまう競合状態があった。
    // ロックを1回取得したまま最後まで保持することでこれを無くす。
    let mut s = lock_state();
    let response = handle_request_locked(req, &mut s);

    // 自動保存。SSPが毎分送るOnMinuteChangeを時計代わりにし、喋れないときや
    // ランダムトークの時刻でないときも、イベントの処理が終わってから確かめる。
    // ロックを保持したまま書く理由はsave::Saverのコメントを参照。
    if parse_event(req) == "OnMinuteChange" {
        if let Some(state) = s.as_mut() {
            let cg = &mut state.codegen;
            cg.saver.autosave(&cg.env.globals, &state.ghost_dir, Instant::now());
        }
    }
    response
}

fn handle_request_locked(req: &str, s: &mut Option<ManatoState>) -> String {
    let refs = parse_all_references(req);
    let event = parse_event(req);
    append_log!(format!("handle_request: raw event=[{}], req.len={}", event, req.len()));

    if let Some(hwnd_val) = parse_header(req, "HWnd") {
        if let Some(state) = s.as_mut() {
            if let Ok(h) = hwnd_val.parse::<u64>() {
                state.hwnd = h;
            }
        }
    }
    // Statusヘッダは「無い＝その状態ではない」を意味するため、
    // ヘッダが無いリクエストでも必ず上書きする。
    // if let Some(..) にすると前回の値が残り続け、
    // 発話が終わったあとも status.talking が true のままになる。
    if let Some(state) = s.as_mut() {
        state.status_raw = parse_header(req, "Status").unwrap_or_default();
    }

    // ★変更: On始まりでないID（Resourceリクエスト）のうち、
    //   version/craftmanだけは値を返す。それ以外は従来通り204。
    // （STATE未初期化でも応答できるよう、下のnot initializedチェックより前に置く）
    if !event.starts_with("On") {
        return match event.as_str() {
            "version" => shiori_resource_response(env!("CARGO_PKG_VERSION")),
            "craftman" =>
                shiori_resource_response("mizuki"),

            _ => not_found_response(),
        };
    }

    // ...以降は変更なし


    let state = match s.as_mut() {
        Some(s) => s,
        None => return error_response("not initialized"),
    };
if state.parse_error.is_some() {
    if event == "OnBoot" {
        let diags = state.parse_error.take().unwrap();
        let mut errors = std::mem::take(&mut state.init_errors);
        // ErrorDescriptionには全件を載せる（バルーン本文は先頭数件に打ち切る）
        errors.extend(diags.iter().map(|d| (d.level.as_str().to_string(), render_header(d))));
        return shiori_response_with_error(
            &format!("\\b[2]\\0パースエラー:\\n{}\\e", render_balloon_list(&diags)),
            &errors
        );
    }
    return not_found_response();
}
    
    // ランダムトーク判定
let actual_event = if event == "OnMinuteChange" {
    if parse_reference(req, 3) != "1" {
        return not_found_response();
    }
    if Instant::now() < state.next_talk_time {
        return not_found_response();
    }
    state.next_talk_time = next_talk_time(state.talk_interval_secs, state.talk_jitter_secs);
    "OnRandomTalk".to_string()
    } else if event == "OnAITalk" {
        // \a やメニューからの手動ランダムトーク
        "OnRandomTalk".to_string()
    } else {
        event.clone()
    };


// 変更後
let ghost_dir = state.ghost_dir.clone();
if DEBUG_LOG.load(Ordering::Relaxed) {
    let _ = std::fs::write(ghost_dir.join("minato_request.log"), req);
}
   let candidates = match state.talks.get(&actual_event) {
    Some(c) if !c.is_empty() => c.clone(),
    _ => return not_found_response(),
};

// Statusヘッダをtalk側から参照できる形に展開する
let mut status_map = IndexMap::new();
for flag in ["talking", "choosing", "minimizing", "induction", "passive", "timecritical", "nouserbreak", "online"] {
  
status_map.insert(
    flag.to_string(),
    Value::Bool(state.status_raw.split(',').any(|s| s.trim() == flag)),
);
}
status_map.insert("raw".to_string(), Value::Str(state.status_raw.clone()));
state.codegen.env.globals.insert("status".to_string(), Value::Map(status_map));

    let script = match state.codegen.gen_event(
        &actual_event,
        &candidates,
        &refs,
        None,
    ) {
        Some(s) => s,
    None => {
    let mut errors: Vec<(String, String)> = state.codegen.take_errors();
    if DEBUG_LOG.load(Ordering::Relaxed) {
        let mut all = std::mem::take(&mut state.init_errors); all.append(&mut errors);
        if !all.is_empty() {
            append_log!(format!("空出力をデバッグ表示: event={}, errors={:?}", actual_event, all));
            return shiori_response_with_error("\\e", &all);
        }
    }
    return not_found_response();
}
    };

    // ↓ 追加
// OnRandomTalk / OnAITalk の結果を save.last_talk に自動保存
if actual_event == "OnRandomTalk" || actual_event == "OnAITalk" {
    let text = script.trim_end_matches("\\e").to_string();
    state.codegen.env.set_path_resolved(
        &["save".to_string(), "last_talk".to_string()],
        &parser::AssignOp::Set,
        codegen::Value::Str(text),
    );
}
let mut errors: Vec<(String, String)> = std::mem::take(&mut state.init_errors);
errors.append(&mut state.codegen.take_errors());

// ↓ 追加: system.* の変更を STATE に即時反映
if let Some(Value::Map(ref m)) = state.codegen.env.globals.get("system") {
    if let Some(v) = m.get("talk_interval") {
        state.talk_interval_secs = v.as_number() as u64;
    }
    if let Some(v) = m.get("talk_jitter") {
        state.talk_jitter_secs = v.as_number() as u64;
    }
    if let Some(v) = m.get("debug_log") {
        DEBUG_LOG.store(v.as_bool(), Ordering::Relaxed);
    }
}

    if errors.is_empty() {
        shiori_response(&script)
    } else {
        shiori_response_with_error(&script, &errors)
    }
}

// ── SHIORI/3.0 プロトコル ─────────────────────────────────

fn parse_event(req: &str) -> String {
    for line in req.lines() {
        if line.starts_with("ID: ") {
            return line["ID: ".len()..].trim().to_string();
        }
    }
    String::new()
}

fn parse_reference(req: &str, n: usize) -> String {
    let key = format!("Reference{}", n);
    for line in req.lines() {
        if line.starts_with(&format!("{}: ", key)) {
            return line[key.len() + 2..].trim().to_string();
        }
    }
    String::new()
}
fn parse_all_references(req: &str) -> HashMap<String, String> {
    let mut refs: HashMap<String, String> = HashMap::new();
    for line in req.lines() {
        if let Some(rest) = line.strip_prefix("Reference") {
            append_log!(format!("ref_line=[{}]", line));
            if let Some((n, val)) = rest.split_once(": ") {
                refs.insert(n.to_string(), val.trim().to_string());
            }
        }
    }
    refs
}

use std::sync::atomic::AtomicU32;

static RNG_STATE: AtomicU32 = AtomicU32::new(0);

/// SplitMix32。
/// 以前はxorshift32を使っていたが、下位ビットの質が悪く、
/// 小さな法での剰余演算で強い周期性・偏りが出ていたため置き換えた。
pub fn next_rand() -> u32 {
    let mut x = RNG_STATE.load(Ordering::Relaxed);
    if x == 0 {
        use std::time::{SystemTime, UNIX_EPOCH};
        x = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos() ^ (d.as_secs() as u32))
            .unwrap_or(12345);
        if x == 0 { x = 12345; }
    }
    x = x.wrapping_add(0x9E3779B9);
    RNG_STATE.store(x, Ordering::Relaxed);

    let mut z = x;
    z = (z ^ (z >> 16)).wrapping_mul(0x21F0AAAD);
    z = (z ^ (z >> 15)).wrapping_mul(0x735A2D97);
    z ^ (z >> 15)
}
/// 次回トーク予定時刻を計算（基本間隔＋揺らぎ）
///
/// interval/jitterはsave.jsonの改ざん・破損や台本の`global system.talk_jitter = ...`
/// 経由で任意のu64値になりうる。巨大な値（例: u64::MAX）だと
/// `jitter + 1`が0にラップして`%`が0除算パニックになったり、
/// `Instant::now() + Duration::from_secs(...)`がInstantの表現可能範囲を
/// 超えてパニックしうるため、現実的な上限でクランプしてから計算する。
const MAX_TALK_DELAY_SECS: u64 = 60 * 60 * 24 * 30; // 30日

fn next_talk_time(interval: u64, jitter: u64) -> Instant {
    let interval = interval.min(MAX_TALK_DELAY_SECS);
    let jitter = jitter.min(MAX_TALK_DELAY_SECS);
    let j = if jitter > 0 { next_rand() as u64 % (jitter + 1) } else { 0 };
    Instant::now() + Duration::from_secs(interval + j)
}

fn shiori_response(script: &str) -> String {
        append_log!(format!("★RESPONSE 200★ value=[{}]", script));
    format!(
        "SHIORI/3.0 200 OK\r\nSender: minato\r\nValue: {}\r\n\r\n",
        script
    )
}
// lib.rs — shiori_response の近くに追加

/// version/craftman等のResourceリクエストへの応答。
/// SHIORI/3.0上はshiori_responseと同じ「200 OK + Value:」形式だが、
/// 台本のトーク出力ではなく固定的なメタ情報を返す用途として区別する。
fn shiori_resource_response(value: &str) -> String {
    format!(
        "SHIORI/3.0 200 OK\r\nSender: minato\r\nValue: {}\r\n\r\n",
        value
    )
}
fn shiori_response_with_error(script: &str, errors: &[(String, String)]) -> String {
    let levels: String = errors.iter()
        .map(|(l, _)| l.as_str())
        .collect::<Vec<_>>()
        .join("\x01");
    let descs: String = errors.iter()
        .map(|(_, d)| d.as_str())
        .collect::<Vec<_>>()
        .join("\x01");
    format!(
        "SHIORI/3.0 200 OK\r\nSender: minato\r\nValue: {}\r\nErrorLevel: {}\r\nErrorDescription: {}\r\n\r\n",
        script, levels, descs
    )
}

fn not_found_response() -> String {
       append_log!(format!("★NOT_FOUND★ called"));
    "SHIORI/3.0 204 No Content\r\nSender: minato\r\n\r\n".to_string()
}

fn error_response(msg: &str) -> String {
    format!(
        "SHIORI/3.0 400 Bad Request\r\nSender: minato\r\nValue: [minato error: {}]\r\n\r\n",
        msg
    )
}

// ── セーブデータ ──────────────────────────────────────────

/// save.jsonのsystem.*を返り値として返す。
/// system.*だけは「台本のトップレベルglobalより、save.jsonに永続化された値を
/// 常に優先する」ため、apply_top_globals適用後にもう一度このsystem.*を
/// 上書きマージする必要があり、その材料として呼び出し元に持ち帰らせる。
fn load_globals(codegen: &mut Codegen, dir: &Path) -> Result<Option<Value>, String> {
    let path = dir.join("save.json");
    if !path.exists() { return Ok(None); }
    let json = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let val = match serde_json::from_str(&json) {
        Ok(v) => v,
        Err(e) => {
            let _msg = format!("save.json corrupt, resetting: {}", e);
            append_log!(_msg);
      let _ = std::fs::rename(&path, dir.join(CORRUPT_BAK));
            return Ok(None);
        }
    };
    let mut persisted_system: Option<Value> = None;
    if let serde_json::Value::Object(map) = val {
        for (k, v) in map {
            let value = json::json_to_value(v);
            if k == "system" {
                merge_system_globals(&mut codegen.env.globals, value.clone());
                persisted_system = Some(value);
            } else {
                codegen.env.globals.insert(k, value);
            }
        }
    }
    Ok(persisted_system)
}
/// save.json由来のsystem.*を、既存のsystem Map（config.tomlデフォルト＋ghost_dir/version）に
/// フィールド単位で上書きマージする。loaded側に存在しないキー（ghost_dir/versionなど）は保持される。
fn merge_system_globals(globals: &mut HashMap<String, Value>, loaded: Value) {
    let loaded_map = match loaded {
        Value::Map(m) => m,
        _ => return,
    };
    let existing = globals.remove("system").unwrap_or(Value::Map(IndexMap::new()));
    let mut existing_map = match existing {
        Value::Map(m) => m,
        _ => IndexMap::new(),
    };
for (k, v) in loaded_map {
    if PERSISTED_SYSTEM_KEYS.contains(&k.as_str()) {
        existing_map.insert(k, v);
    }
}
    globals.insert("system".to_string(), Value::Map(existing_map));
}


// parse_header ヘルパーを追加（lib.rs 末尾あたりに）
fn parse_header(req: &str, name: &str) -> Option<String> {
    let prefix = format!("{}: ", name);
    for line in req.lines() {
        if line.starts_with(&prefix) {
            return Some(line[prefix.len()..].trim().to_string());
        }
    }
    None
}

/// STATEのロックを取得する。
/// gen_event中のパニックでMutexがpoisonされても、Rust側のデータ構造自体は
/// 有効なままなので、poisonを無視して中身を取り出す。
/// （poisonのまま放置すると、一度のパニックで以降すべてのリクエストが
///   lock errorになり、unloadでのセーブも失われる）
fn lock_state() -> std::sync::MutexGuard<'static, Option<ManatoState>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// LOG_DIRのロックを取得する。lock_stateと同じ理由でpoisonを無視して回復する。
/// 以前はappend_log!マクロが`if let Ok(d) = LOG_DIR.lock()`で握り潰していたため、
/// LOG_DIRを保持している間に一度でもpanicが起きてpoisonされると、
/// 以後プロセス寿命の間ずっとログが黙って出力されなくなっていた
/// （中身のPathBuf自体は壊れておらず、回復して問題ない）。
pub(crate) fn lock_log_dir() -> std::sync::MutexGuard<'static, PathBuf> {
    LOG_DIR.lock().unwrap_or_else(|e| e.into_inner())
}

/// STATEが既に初期化済みかどうかを判定する。
/// load()のガード（loaduで初期化済みならloadは無視する）の判定部分を
/// 切り出したもの。HGLOBALを介さずに直接テストできるようにするため。
fn is_already_initialized() -> bool {
    lock_state().is_some()
}
#[cfg(test)]
pub(crate) static TEST_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());
// lib.rs の末尾に追加

#[cfg(test)]
mod save_load_tests {
    use super::*;  // lib.rs のスコープなので save_globals/load_globals が見える
    use tempfile::TempDir;
    use indexmap::IndexMap;
    use crate::codegen::{Codegen, Value};

    fn make_gen() -> Codegen {
        let mut chars = HashMap::new();
        chars.insert("湊".to_string(), "\\0".to_string());
        Codegen::new(chars, HashMap::new(), std::path::PathBuf::from("."))
    }

    fn temp_dir() -> TempDir {
        tempfile::tempdir().expect("tempdir作成失敗")
    }

    // ── 基本型のラウンドトリップ ────────────────────────────

    #[test]
    fn test_roundtrip_primitives() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir();
        let mut cg = make_gen();

        // 数値・文字列・bool・Nullを混在させて保存
        let mut m = IndexMap::new();
        m.insert("訪問回数".to_string(), Value::Number(42.0));
        m.insert("名前".to_string(),     Value::Str("朝霧湊".to_string()));
        m.insert("フラグ".to_string(),   Value::Bool(true));
        m.insert("未設定".to_string(),   Value::Null);
        cg.env.globals.insert("save".to_string(), Value::Map(m));

        // 保存
        save_globals(&cg.env.globals, dir.path()).expect("save失敗");

        // 別のCodegenで読み直す
        let mut gen2 = make_gen();
        load_globals(&mut gen2, dir.path()).expect("load失敗");

        let save = match gen2.env.globals.get("save") {
            Some(Value::Map(m)) => m.clone(),
            _ => panic!("saveキーが存在しない"),
        };

        assert_eq!(save["訪問回数"].as_number(), 42.0);
        assert_eq!(save["名前"].to_display(),    "朝霧湊");
        assert!(matches!(save["フラグ"], Value::Bool(true)));
        // Nullはsave_globalsでjson::Nullになり復元される
        assert!(matches!(save["未設定"], Value::Null));
    }

    // ── 浮動小数点の精度 ────────────────────────────────────

    #[test]
    fn test_roundtrip_float() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir();
        let mut cg = make_gen();

        let mut m = IndexMap::new();
        m.insert("体重".to_string(), Value::Number(57.8));
        m.insert("pi".to_string(),   Value::Number(std::f64::consts::PI));
        cg.env.globals.insert("save".to_string(), Value::Map(m));

        save_globals(&cg.env.globals, dir.path()).expect("save失敗");

        let mut gen2 = make_gen();
        load_globals(&mut gen2, dir.path()).expect("load失敗");

        let save = match gen2.env.globals.get("save") {
            Some(Value::Map(m)) => m.clone(),
            _ => panic!("saveキーが存在しない"),
        };

        // f64 → JSON → f64 で誤差が出ないか
        assert!((save["体重"].as_number() - 57.8).abs() < 1e-10);
        assert!((save["pi"].as_number() - std::f64::consts::PI).abs() < 1e-10);
    }

    // ── ネストしたMap ────────────────────────────────────────

    #[test]
    fn test_roundtrip_nested_map() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir();
        let mut cg = make_gen();

        // save.stats.win = 10, save.stats.lose = 3
        let mut stats = IndexMap::new();
        stats.insert("win".to_string(),  Value::Number(10.0));
        stats.insert("lose".to_string(), Value::Number(3.0));

        let mut m = IndexMap::new();
        m.insert("stats".to_string(), Value::Map(stats));
        cg.env.globals.insert("save".to_string(), Value::Map(m));

        save_globals(&cg.env.globals, dir.path()).expect("save失敗");

        let mut gen2 = make_gen();
        load_globals(&mut gen2, dir.path()).expect("load失敗");

        let save = match gen2.env.globals.get("save") {
            Some(Value::Map(m)) => m.clone(),
            _ => panic!("saveキーが存在しない"),
        };

        let stats = match save.get("stats") {
            Some(Value::Map(m)) => m.clone(),
            _ => panic!("stats キーが存在しない"),
        };
        assert_eq!(stats["win"].as_number(),  10.0);
        assert_eq!(stats["lose"].as_number(), 3.0);
    }

    // ── 配列 ─────────────────────────────────────────────────

    #[test]
    fn test_roundtrip_array() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir();
        let mut cg = make_gen();

        let arr = Value::Array(vec![
            Value::Str("りんご".to_string()),
            Value::Str("みかん".to_string()),
            Value::Number(3.0),
        ]);
        let mut m = IndexMap::new();
        m.insert("履歴".to_string(), arr);
        cg.env.globals.insert("save".to_string(), Value::Map(m));

        save_globals(&cg.env.globals, dir.path()).expect("save失敗");

        let mut gen2 = make_gen();
        load_globals(&mut gen2, dir.path()).expect("load失敗");

        let save = match gen2.env.globals.get("save") {
            Some(Value::Map(m)) => m.clone(),
            _ => panic!("saveキーが存在しない"),
        };

        let arr = match save.get("履歴") {
            Some(Value::Array(a)) => a.clone(),
            _ => panic!("履歴キーが存在しない"),
        };
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0].to_display(), "りんご");
        assert_eq!(arr[1].to_display(), "みかん");
        assert_eq!(arr[2].as_number(),  3.0);
    }

    // ── IndexMapのキー順序 ───────────────────────────────────
    // serde_jsonのpreserve_orderにより、save.* のキー順が
    // 保存→読み込みを経ても台本で入れた順のまま保たれるか

    #[test]
    fn test_roundtrip_key_order() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir();
        let mut cg = make_gen();

        let keys = vec!["z", "a", "m", "b"];
        let mut m = IndexMap::new();
        for k in &keys {
            m.insert(k.to_string(), Value::Number(1.0));
        }
        cg.env.globals.insert("save".to_string(), Value::Map(m));

        save_globals(&cg.env.globals, dir.path()).expect("save失敗");

        let mut gen2 = make_gen();
        load_globals(&mut gen2, dir.path()).expect("load失敗");

        let save = match gen2.env.globals.get("save") {
            Some(Value::Map(m)) => m.clone(),
            _ => panic!("saveキーが存在しない"),
        };

        let restored_keys: Vec<&str> = save.keys().map(|s| s.as_str()).collect();
        assert_eq!(restored_keys, keys, "キー順が保たれていない");
    }

    // ── 深すぎる値はその項目だけ保存しない ──────────────────

    #[test]
    fn test_too_deep_save_item_is_skipped() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir();
        let mut cg = make_gen();

        let mut deep = Value::Null;
        for _ in 0..(json::MAX_DEPTH + 10) { deep = Value::Array(vec![deep]); }
        let mut m = IndexMap::new();
        m.insert("deep".to_string(), deep);
        m.insert("ok".to_string(), Value::Number(3.0));
        cg.env.globals.insert("save".to_string(), Value::Map(m));

        save_globals(&cg.env.globals, dir.path()).expect("save失敗");

        let mut gen2 = make_gen();
        load_globals(&mut gen2, dir.path()).expect("load失敗");
        let Some(Value::Map(save)) = gen2.env.globals.get("save") else { panic!("saveが無い") };
        assert!(!save.contains_key("deep"), "深すぎる項目は保存されないはず");
        assert!(matches!(save.get("ok"), Some(Value::Number(n)) if *n == 3.0));
    }


    
    // ── save.jsonが存在しない場合 ────────────────────────────

    #[test]
    fn test_load_no_file() {
        let dir = temp_dir();
        let mut cg = make_gen();
        // ファイルがなくてもエラーにならない
        let result = load_globals(&mut cg, dir.path());
        assert!(result.is_ok());
        // saveキーは存在しない
        assert!(cg.env.globals.get("save").is_none());
    }

    // ── save.jsonが壊れている場合 ────────────────────────────

    #[test]
    fn test_load_corrupt_file() {
        let dir = temp_dir();
        // 不正なJSONを書く
        std::fs::write(dir.path().join("save.json"), b"{ broken json }")
            .expect("書き込み失敗");

        let mut cg = make_gen();
        // パニックせずOkを返し、バックアップを作る
        let result = load_globals(&mut cg, dir.path());
        assert!(result.is_ok());

        // save.json.bak が作られているか
        assert!(dir.path().join("save.json.corrupt.bak").exists(), "bakファイルが作られていない");
        // saveキーは空のまま
        assert!(cg.env.globals.get("save").is_none());
    }

    // ── アトミック書き込み（tmpファイルが残らない）──────────

    #[test]
    fn test_save_no_tmp_remains() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir();
        let mut cg = make_gen();
        let mut m = IndexMap::new();
        m.insert("x".to_string(), Value::Number(1.0));
        cg.env.globals.insert("save".to_string(), Value::Map(m));

        save_globals(&cg.env.globals, dir.path()).expect("save失敗");

        // .tmp が残っていないこと
        assert!(!dir.path().join("save.json.tmp").exists(), "tmpファイルが残っている");
        // 正規ファイルは存在する
        assert!(dir.path().join("save.json").exists());
    }



#[cfg(test)]
mod load_guard_tests {
    use super::*;
    use tempfile::TempDir;

    fn make_minimal_ghost_dir() -> TempDir {
        let dir = tempfile::tempdir().expect("tempdir作成失敗");
        std::fs::write(
            dir.path().join("config.toml"),
            "[characters]\n\"湊\" = \"\\\\0\"\n",
        ).expect("config.toml書き込み失敗");
        std::fs::create_dir(dir.path().join("talks")).expect("talksディレクトリ作成失敗");
        std::fs::write(
            dir.path().join("talks").join("main.mnt"),
            "OnBoot => {\n    湊: おはよう\n}\n",
        ).expect("main.mnt書き込み失敗");
        dir
    }
     
            #[test]
fn test_is_already_initialized_reflects_state() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());

    // 前提: STATEが空
    if let Ok(mut s) = STATE.lock() { *s = None; }
    assert!(!is_already_initialized(), "STATEが空なのにtrueを返している");

    let dir = make_minimal_ghost_dir();
    let state = init(dir.path()).expect("init失敗");
    if let Ok(mut s) = STATE.lock() { *s = Some(state); }

    assert!(is_already_initialized(), "STATEに値があるのにfalseを返している");

    if let Ok(mut s) = STATE.lock() { *s = None; }
}

#[test]
fn test_lock_log_dir_recovers_after_poison() {
    // LOG_DIRを保持したまま別スレッドをわざとpanicさせてpoisonする。
    // 以前はappend_log!が`if let Ok(d) = LOG_DIR.lock()`で握り潰していたため、
    // 一度poisonされると以後ずっとログが黙って出なくなっていた。
    // lock_log_dirはlock_stateと同様にpoisonを無視して回復するべき。
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());

    let _ = std::thread::spawn(|| {
        let _d = super::lock_log_dir();
        panic!("intentional poison for test_lock_log_dir_recovers_after_poison");
    }).join();

    // poison後もlock_log_dirで取得でき、中身も読み書きできること
    {
        let mut d = super::lock_log_dir();
        *d = PathBuf::from("poison_recovery_test");
    }
    {
        let d = super::lock_log_dir();
        assert_eq!(
            *d, PathBuf::from("poison_recovery_test"),
            "poison後にLOG_DIRの内容が壊れている/取得できていない"
        );
    }

    // 他のテストに影響しないよう既定値に戻しておく
    {
        let mut d = super::lock_log_dir();
        *d = PathBuf::new();
    }
}

}

#[test]
fn test_panic_bak_and_corrupt_bak_coexist() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = temp_dir();
    let mut cg = make_gen();
    let mut m = IndexMap::new();
    m.insert("x".to_string(), Value::Number(1.0));
    cg.env.globals.insert("save".to_string(), Value::Map(m));

    // パニック退避を作る
    save::reset_panic_state();
    save_globals(&cg.env.globals, dir.path()).expect("1回目のsave失敗");
    save::mark_panicked();
    save_globals(&cg.env.globals, dir.path()).expect("2回目のsave失敗");
    assert!(dir.path().join(PANIC_BAK).exists(), "パニック退避が作られていない");

    // その後にsave.jsonが壊れ、破損退避が走る
    std::fs::write(dir.path().join("save.json"), b"{ broken json }").unwrap();
    let mut gen2 = make_gen();
    load_globals(&mut gen2, dir.path()).expect("load失敗");

    assert!(dir.path().join(CORRUPT_BAK).exists(), "破損退避が作られていない");
    assert!(
        dir.path().join(PANIC_BAK).exists(),
        "破損退避がパニック退避を消している"
    );
    let bak = std::fs::read_to_string(dir.path().join(PANIC_BAK)).unwrap();
    assert!(bak.contains("1"), "パニック退避の中身が壊れている: {}", bak);

    save::reset_panic_state();
}


#[test]
fn test_save_json_not_clobbered_after_parse_error_boot() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(mut s) = STATE.lock() { *s = None; }

    let dir = tempfile::tempdir().expect("tempdir作成失敗");
    std::fs::write(
        dir.path().join("save.json"),
        r#"{"save":{"訪問回数":42}}"#,
    ).expect("save.json書き込み失敗");
    std::fs::write(
        dir.path().join("config.toml"),
        "[characters]\n\"湊\" = \"\\\\0\"\n",
    ).expect("config.toml書き込み失敗");
    std::fs::create_dir(dir.path().join("talks")).expect("talks作成失敗");
    std::fs::write(
        dir.path().join("talks").join("main.mnt"),
        "OnBoot {\n    湊: おはよう\n}\n",
    ).expect("main.mnt書き込み失敗");

    let state = init(dir.path()).expect("init失敗");
    assert!(state.load_failed, "ロード失敗フラグが立っていない");
    if let Ok(mut s) = STATE.lock() { *s = Some(state); }

    // OnBootでparse_errorがtakeされる
    let req = "SEND SHIORI/3.0\r\nID: OnBoot\r\nSender: SSP\r\nCharset: UTF-8\r\n\r\n";
    let _ = handle_request(req);

    unload();

    let json = std::fs::read_to_string(dir.path().join("save.json")).expect("save.jsonが消えている");
    assert!(json.contains("42"), "パースエラー起動でsave.jsonが上書きされた: {}", json);

    if let Ok(mut s) = STATE.lock() { *s = None; }
}

#[test]
fn test_next_talk_time_does_not_panic_on_huge_values() {
    // jitter+1がu64::MAXからラップして0除算になる、あるいはInstant加算が
    // オーバーフローするケースを再現し、パニックしないことを確認する
    let _ = next_talk_time(u64::MAX, u64::MAX);
    let _ = next_talk_time(0, u64::MAX);
    let _ = next_talk_time(u64::MAX, 0);
}

#[test]
fn test_save_json_huge_talk_jitter_does_not_crash_init() {
    // save.jsonが改ざん/破損してtalk_jitterに巨大な数値が入っていても
    // ロード直後の次回トーク時刻計算でパニックしないこと
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(mut s) = STATE.lock() { *s = None; }

    let dir = tempfile::tempdir().expect("tempdir作成失敗");
    std::fs::write(
        dir.path().join("save.json"),
        r#"{"system":{"talk_jitter":1e20}}"#,
    ).expect("save.json書き込み失敗");
    std::fs::write(
        dir.path().join("config.toml"),
        "[characters]\n\"湊\" = \"\\\\0\"\n",
    ).expect("config.toml書き込み失敗");
    std::fs::create_dir(dir.path().join("talks")).expect("talks作成失敗");
    std::fs::write(
        dir.path().join("talks").join("main.mnt"),
        "OnBoot => {\n    湊: おはよう\n}\n",
    ).expect("main.mnt書き込み失敗");

    let _state = init(dir.path()).expect("init失敗");

    if let Ok(mut s) = STATE.lock() { *s = None; }
}

#[test]
    fn test_panic_flag_triggers_backup_on_save() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir();
        let mut cg = make_gen();
        let mut m = IndexMap::new();
        m.insert("x".to_string(), Value::Number(1.0));
        cg.env.globals.insert("save".to_string(), Value::Map(m));

        save::reset_panic_state();
        save_globals(&cg.env.globals, dir.path()).expect("1回目のsave失敗");
        assert!(!dir.path().join("save.json.panic.bak").exists(), "パニックしていないのにbakが作られている");

        // 値を変えてから、パニック済みの状態で保存
        cg.env.globals.insert("save".to_string(), Value::Map({
            let mut m = IndexMap::new();
            m.insert("x".to_string(), Value::Number(2.0));
            m
        }));
        save::mark_panicked();
        save_globals(&cg.env.globals, dir.path()).expect("2回目のsave失敗");

        assert!(dir.path().join("save.json.panic.bak").exists(), "パニック後の保存でbakが作られていない");
        let bak = std::fs::read_to_string(dir.path().join("save.json.panic.bak")).unwrap();
        assert!(bak.contains("1"), "bakが上書き前の内容になっていない: {}", bak);
        let cur = std::fs::read_to_string(dir.path().join("save.json")).unwrap();
        assert!(cur.contains("2"), "本体が最新の内容になっていない: {}", cur);

        save::reset_panic_state();
    }

    #[test]
    fn test_backup_skipped_when_no_existing_save() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir();
        let mut cg = make_gen();
        let mut m = IndexMap::new();
        m.insert("x".to_string(), Value::Number(1.0));
        cg.env.globals.insert("save".to_string(), Value::Map(m));

        save::mark_panicked();
        save_globals(&cg.env.globals, dir.path()).expect("save失敗");
        assert!(!dir.path().join("save.json.panic.bak").exists(), "退避元が無いのにbakが作られている");

        save::reset_panic_state();
    }

}

// ★ここから新しい独立モジュール
#[cfg(test)]
mod request_log_tests {
    use super::*;
    use tempfile::TempDir;

    fn make_ghost_dir_with_debug_log(debug_log: bool) -> TempDir {
        let dir = tempfile::tempdir().expect("tempdir作成失敗");
        std::fs::write(
            dir.path().join("config.toml"),
            format!("[characters]\n\"湊\" = \"\\\\0\"\n\n[settings]\ndebug_log = {}\n", debug_log),
        ).expect("config.toml書き込み失敗");
        std::fs::create_dir(dir.path().join("talks")).expect("talksディレクトリ作成失敗");
        std::fs::write(
            dir.path().join("talks").join("main.mnt"),
            "OnBoot => {\n    湊: おはよう\n}\n",
        ).expect("main.mnt書き込み失敗");
        dir
    }


    #[test]
fn test_top_level_global_errors_reported_once() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().expect("tempdir作成失敗");
    std::fs::write(
        dir.path().join("config.toml"),
        "[characters]\n\"湊\" = \"\\\\0\"\n",
    ).expect("config.toml書き込み失敗");
    std::fs::create_dir(dir.path().join("talks")).expect("talks作成失敗");
    std::fs::write(
        dir.path().join("talks").join("main.mnt"),
        "global save.x = 1 / 0\nOnBoot => {\n    湊: おはよう\n}\n",
    ).expect("main.mnt書き込み失敗");

    let state = init(dir.path()).expect("init失敗");
    assert!(!state.init_errors.is_empty(), "トップレベルglobalのエラーが回収されていない");
    assert!(state.codegen.errors.is_empty(), "codegen.errorsに残っている");

    if let Ok(mut s) = STATE.lock() { *s = Some(state); }

    let req = "SEND SHIORI/3.0\r\nID: OnBoot\r\nSender: SSP\r\nCharset: UTF-8\r\n\r\n";
    let res1 = handle_request(req);
    assert!(res1.contains("ErrorDescription"), "初回応答にエラーが載っていない");
    assert!(res1.contains("トップレベル"), "帰属が分かる文言が付いていない");

    let res2 = handle_request(req);
    assert!(!res2.contains("トップレベル"), "2回目にも初期化エラーが出ている");

    if let Ok(mut s) = STATE.lock() { *s = None; }
}

    #[test]
fn test_top_level_global_notice_is_not_reported() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().expect("tempdir作成失敗");
    std::fs::write(
        dir.path().join("config.toml"),
        "[characters]\n\"湊\" = \"\\\\0\"\n",
    ).expect("config.toml書き込み失敗");
    std::fs::create_dir(dir.path().join("talks")).expect("talks作成失敗");
    // save.未定義キー への参照はnoticeを出すが、
    // ?= による初期化は台本として正常な書き方なので通知すべきでない
    std::fs::write(
        dir.path().join("talks").join("main.mnt"),
        "global save.x = system['存在しないキー']\nOnBoot => {\n    湊: おはよう\n}\n",
    ).expect("main.mnt書き込み失敗");

    let state = init(dir.path()).expect("init失敗");
    assert!(
        state.init_errors.is_empty(),
        "noticeがinit_errorsに残っている: {:?}",
        state.init_errors
    );

    if let Ok(mut s) = STATE.lock() { *s = Some(state); }
    let req = "SEND SHIORI/3.0\r\nID: OnBoot\r\nSender: SSP\r\nCharset: UTF-8\r\n\r\n";
    let res = handle_request(req);
    assert!(!res.contains("ErrorDescription"), "noticeが応答に載っている: {}", res);
    if let Ok(mut s) = STATE.lock() { *s = None; }
}
#[test]
fn test_top_level_global_cannot_override_persisted_system_setting() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().expect("tempdir作成失敗");
    // 過去にユーザーがtalk_intervalを300に変更し、save.jsonに永続化された想定
    std::fs::write(
        dir.path().join("save.json"),
        r#"{"system":{"talk_interval":300}}"#,
    ).expect("save.json書き込み失敗");
    std::fs::write(
        dir.path().join("config.toml"),
        "[characters]\n\"湊\" = \"\\\\0\"\n\n[settings]\ntalk_interval_secs = 60\n",
    ).expect("config.toml書き込み失敗");
    std::fs::create_dir(dir.path().join("talks")).expect("talks作成失敗");
    // 台本側はconfig.tomlと同じ60を「初期値のつもり」で書いている
    std::fs::write(
        dir.path().join("talks").join("main.mnt"),
        "global system.talk_interval = 60\nOnBoot => {\n    湊: おはよう\n}\n",
    ).expect("main.mnt書き込み失敗");

    let state = init(dir.path()).expect("init失敗");

    // save.jsonの300が勝つべき（台本の60に上書きされてはいけない）
    assert_eq!(state.talk_interval_secs, 300, "台本のトップレベルglobalが永続設定を上書きしている");
}

#[test]
fn test_save_star_still_gets_default_fill_after_load() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e|e.into_inner());
    let dir = tempfile::tempdir().expect("tempdir作成失敗");
    // save.jsonには古いフィールドだけあり、新しいフィールドは無い想定
    std::fs::write(
        dir.path().join("save.json"),
        r#"{"save":{"訪問回数":5}}"#,
    ).expect("save.json書き込み失敗");
    std::fs::write(
        dir.path().join("config.toml"),
        "[characters]\n\"湊\" = \"\\\\0\"\n",
    ).expect("config.toml書き込み失敗");
    std::fs::create_dir(dir.path().join("talks")).expect("talks作成失敗");
    // 台本更新で新フィールドを追加、?=で初期化する意図
    std::fs::write(
        dir.path().join("talks").join("main.mnt"),
        "global save.好感度 ?= 0\nOnBoot => {\n    湊: ${save.訪問回数}/${save.好感度}\n}\n",
    ).expect("main.mnt書き込み失敗");

    let state = init(dir.path()).expect("init失敗");
    match state.codegen.env.globals.get("save") {
        Some(codegen::Value::Map(m)) => {
            assert_eq!(m["訪問回数"].as_number(), 5.0, "既存フィールドが失われている");
            assert_eq!(m["好感度"].as_number(), 0.0, "新フィールドの?=初期化が効いていない");
        }
        other => panic!("saveが存在しない: {:?}", other),
    }
}


#[test]
fn test_status_header_reflected_in_talk() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().expect("tempdir作成失敗");
    std::fs::write(
        dir.path().join("config.toml"),
        "[characters]\n\"湊\" = \"\\\\0\"\n",
    ).expect("config.toml書き込み失敗");
    std::fs::create_dir(dir.path().join("talks")).expect("talks作成失敗");
    std::fs::write(
        dir.path().join("talks").join("main.mnt"),
        "OnBoot => {\n    湊: ${status.talking}/${status.minimizing}\n}\n",
    ).expect("main.mnt書き込み失敗");

    let state = init(dir.path()).expect("init失敗");
    if let Ok(mut s) = STATE.lock() { *s = Some(state); }

    let req = "SEND SHIORI/3.0\r\nID: OnBoot\r\nSender: SSP\r\nCharset: UTF-8\r\nStatus: talking,balloon(0=2/1=0)\r\n\r\n";
    let res = handle_request(req);
    assert!(res.contains("true/false"), "Statusヘッダがtalking=trueとして反映されていない: {}", res);

    if let Ok(mut s) = STATE.lock() { *s = None; }
}

#[test]
fn test_status_header_absent_defaults_to_empty() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().expect("tempdir作成失敗");
    std::fs::write(
        dir.path().join("config.toml"),
        "[characters]\n\"湊\" = \"\\\\0\"\n",
    ).expect("config.toml書き込み失敗");
    std::fs::create_dir(dir.path().join("talks")).expect("talks作成失敗");
    std::fs::write(
        dir.path().join("talks").join("main.mnt"),
        "OnBoot => {\n    湊: ${status.talking}\n}\n",
    ).expect("main.mnt書き込み失敗");

    let state = init(dir.path()).expect("init失敗");
    if let Ok(mut s) = STATE.lock() { *s = Some(state); }

    let req = "SEND SHIORI/3.0\r\nID: OnBoot\r\nSender: SSP\r\nCharset: UTF-8\r\n\r\n";
    let res = handle_request(req);
    assert!(res.contains("false"), "Statusヘッダ無しでtalkingがfalse以外になっている: {}", res);

    if let Ok(mut s) = STATE.lock() { *s = None; }
}



#[test]
fn test_status_header_cleared_when_absent_in_later_request() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().expect("tempdir作成失敗");
    std::fs::write(
        dir.path().join("config.toml"),
        "[characters]\n\"湊\" = \"\\\\0\"\n",
    ).expect("config.toml書き込み失敗");
    std::fs::create_dir(dir.path().join("talks")).expect("talks作成失敗");
    std::fs::write(
        dir.path().join("talks").join("main.mnt"),
        "OnBoot => {\n    湊: ${status.talking}\n}\n",
    ).expect("main.mnt書き込み失敗");

    let state = init(dir.path()).expect("init失敗");
    if let Ok(mut s) = STATE.lock() { *s = Some(state); }

    let with_status = "SEND SHIORI/3.0\r\nID: OnBoot\r\nSender: SSP\r\nCharset: UTF-8\r\nStatus: talking\r\n\r\n";
    let res1 = handle_request(with_status);
    assert!(res1.contains("true"), "Statusありでtalkingがtrueになっていない: {}", res1);

    // Statusヘッダの無いリクエストでは前回の値が残ってはいけない
    let without_status = "SEND SHIORI/3.0\r\nID: OnBoot\r\nSender: SSP\r\nCharset: UTF-8\r\n\r\n";
    let res2 = handle_request(without_status);
    assert!(
        res2.contains("Value: \\0false"),
        "Statusヘッダが無いのに前回のtalking=trueが持ち越されている: {}",
        res2
    );

    if let Ok(mut s) = STATE.lock() { *s = None; }
}

#[test]
fn test_version_and_craftman_respond_without_initialized_state() {
    // handle_requestはHWnd/Status反映と本処理を1回のロックにまとめて
    // いるが、version/craftmanのようなOn始まりでないResourceリクエストは
    // STATEが未初期化（loadu/load前や、unload後）でも応答できる必要がある。
    // ロック統合時にnot initializedチェックの前後を誤って入れ替えると
    // ここが壊れる。
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(mut s) = STATE.lock() { *s = None; }

    let version_req = "SEND SHIORI/3.0\r\nID: version\r\nSender: SSP\r\nCharset: UTF-8\r\n\r\n";
    let res = handle_request(version_req);
    assert!(res.contains("200 OK"), "STATE未初期化でversionが200を返していない: {}", res);
    assert!(res.contains(env!("CARGO_PKG_VERSION")), "versionの値が返っていない: {}", res);

    let craftman_req = "SEND SHIORI/3.0\r\nID: craftman\r\nSender: SSP\r\nCharset: UTF-8\r\n\r\n";
    let res = handle_request(craftman_req);
    assert!(res.contains("200 OK"), "STATE未初期化でcraftmanが200を返していない: {}", res);

    // 一方、On始まりのイベントは従来通りnot initializedエラーになる
    let onboot_req = "SEND SHIORI/3.0\r\nID: OnBoot\r\nSender: SSP\r\nCharset: UTF-8\r\n\r\n";
    let res = handle_request(onboot_req);
    assert!(res.contains("not initialized"), "STATE未初期化でOnBootがnot initializedにならない: {}", res);
}

    #[test]
    fn test_request_log_not_written_when_debug_log_off() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = make_ghost_dir_with_debug_log(false);
        let state = init(dir.path()).expect("init失敗");
        if let Ok(mut s) = STATE.lock() { *s = Some(state); }

        let req = "SEND SHIORI/3.0\r\nID: OnBoot\r\nSender: SSP\r\nCharset: UTF-8\r\n\r\n";
        let _ = handle_request(req);

        assert!(!dir.path().join("minato_request.log").exists(), "debug_log=falseなのにログファイルが作られている");

        if let Ok(mut s) = STATE.lock() { *s = None; }
    }

    #[test]
    fn test_request_log_written_when_debug_log_on() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = make_ghost_dir_with_debug_log(true);
        let state = init(dir.path()).expect("init失敗");
        if let Ok(mut s) = STATE.lock() { *s = Some(state); }

        let req = "SEND SHIORI/3.0\r\nID: OnBoot\r\nSender: SSP\r\nCharset: UTF-8\r\n\r\n";
        let _response = handle_request(req);

        assert!(dir.path().join("minato_request.log").exists(), "debug_log=trueなのにログファイルが作られていない");

        if let Ok(mut s) = STATE.lock() { *s = None; }
    }

    
#[test]
fn test_panic_bak_notice_is_reported_once_per_incident() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let dir = make_ghost_dir_with_debug_log(false);
    std::fs::write(dir.path().join(PANIC_BAK), b"{}").unwrap();

    let s1 = init(dir.path()).expect("1回目のinit失敗");
    assert!(
        s1.init_errors.iter().any(|(_, m)| m.contains(PANIC_BAK)),
        "初回に退避の通知が出ていない: {:?}", s1.init_errors
    );
    assert!(dir.path().join(PANIC_BAK_NOTIFIED).exists(), "マーカーが作られていない");

    let s2 = init(dir.path()).expect("2回目のinit失敗");
    assert!(
        !s2.init_errors.iter().any(|(_, m)| m.contains(PANIC_BAK)),
        "2回目にも通知が出ている: {:?}", s2.init_errors
    );

    // 新しいインシデント相当（save_globalsがマーカーを消した状態）
    std::fs::remove_file(dir.path().join(PANIC_BAK_NOTIFIED)).unwrap();
    let s3 = init(dir.path()).expect("3回目のinit失敗");
    assert!(
        s3.init_errors.iter().any(|(_, m)| m.contains(PANIC_BAK)),
        "新しいインシデントで通知が出ていない: {:?}", s3.init_errors
    );
}

#[test]
fn test_panic_bak_notice_delivered_even_on_parse_error() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(mut s) = STATE.lock() { *s = None; }

    let dir = tempfile::tempdir().expect("tempdir作成失敗");
    std::fs::write(
        dir.path().join("config.toml"),
        "[characters]\n\"湊\" = \"\\\\0\"\n",
    ).expect("config.toml書き込み失敗");
    std::fs::create_dir(dir.path().join("talks")).expect("talks作成失敗");
    // 「=>」を忘れた壊れた台本
    std::fs::write(
        dir.path().join("talks").join("main.mnt"),
        "OnBoot {\n    湊: おはよう\n}\n",
    ).expect("main.mnt書き込み失敗");

    std::fs::write(dir.path().join(PANIC_BAK), b"{}").unwrap();

    let state = init(dir.path()).expect("init失敗");
    assert!(state.parse_error.is_some(), "パースエラー状態になっていない");
    assert!(
        state.init_errors.iter().any(|(_, m)| m.contains(PANIC_BAK)),
        "パースエラー経路でinit_errorsが捨てられている: {:?}", state.init_errors
    );

    if let Ok(mut s) = STATE.lock() { *s = Some(state); }

    let req = "SEND SHIORI/3.0\r\nID: OnBoot\r\nSender: SSP\r\nCharset: UTF-8\r\n\r\n";
    let res = handle_request(req);
    assert!(res.contains("ErrorDescription"), "エラーが応答に載っていない: {}", res);
    assert!(res.contains(PANIC_BAK), "退避の通知が届いていない: {}", res);
    assert!(res.contains("パースエラー"), "パースエラー本体が届いていない: {}", res);

    // 2回目には出ない（takeが効いている）
    let res2 = handle_request(req);
    assert!(!res2.contains(PANIC_BAK), "2回目にも通知が出ている: {}", res2);

    if let Ok(mut s) = STATE.lock() { *s = None; }
}
}


// ── バルーン本文・ErrorDescriptionの出力形式の確認 ──
#[cfg(test)]
fn init_with_main(main: &str, extra: &[(&str, &str)]) -> ManatoState {
    let dir = tempfile::tempdir().expect("tempdir作成失敗");
    std::fs::write(
        dir.path().join("config.toml"),
        "[characters]\n\"湊\" = \"\\\\0\"\n",
    ).expect("config.toml書き込み失敗");
    std::fs::create_dir(dir.path().join("talks")).expect("talks作成失敗");
    std::fs::write(dir.path().join("talks").join("main.mnt"), main).expect("main.mnt書き込み失敗");
    for (name, body) in extra {
        std::fs::write(dir.path().join("talks").join(name), body).expect("書き込み失敗");
    }
    let state = init(dir.path()).expect("init失敗");
    drop(dir);
    state
}


/// initした状態でOnBootを送り、(バルーン本文, ErrorDescription) を返す。
#[cfg(test)]
fn boot_error_parts(state: ManatoState) -> (String, String) {
    if let Ok(mut s) = STATE.lock() { *s = Some(state); }
    let req = "SEND SHIORI/3.0\r\nID: OnBoot\r\nSender: SSP\r\nCharset: UTF-8\r\n\r\n";
    let res = handle_request(req);
    if let Ok(mut s) = STATE.lock() { *s = None; }
    let header = |name: &str| res.lines()
        .find_map(|l| l.strip_prefix(name))
        .unwrap_or_else(|| panic!("{}が無い: {}", name, res))
        .to_string();
    (header("Value: "), header("ErrorDescription: "))
}

#[test]
fn test_balloon_preprocess_error_has_file_name() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let state = init_with_main("OnBoot => {\n    let x =\n}\n", &[]);
    let (body, desc) = boot_error_parts(state);
    let expected = "main.mntの2行目: 代入する値がありません。「let x =」の後に値を書いてください。";
    assert_eq!(body, format!("\\b[2]\\0パースエラー:\\n{}\\e", expected));
    assert_eq!(desc, expected);
}

#[test]
fn test_balloon_preprocess_error_in_included_file() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let state = init_with_main(
        "include \"sub.mnt\"\nOnBoot => {\n    湊: おはよう\n}\n",
        &[("sub.mnt", "OnClose => {\n    let y =\n}\n")],
    );
    let (body, _) = boot_error_parts(state);
    assert!(body.contains("\\nsub.mntの2行目: "), "include先のファイル名が付いていない: {}", body);
}

#[test]
fn test_balloon_unclosed_brace_shows_hint_on_next_line() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let state = init_with_main("OnBoot => {\n    湊: おはよう\n", &[]);
    let (body, desc) = boot_error_parts(state);
    assert_eq!(
        body,
        "\\b[2]\\0パースエラー:\\nmain.mntの1行目: 1行目の「{」が閉じられていません\\nヒント: 対応する「}」を書いてください\\e"
    );
    assert_eq!(desc, "main.mntの1行目: 1行目の「{」が閉じられていません ヒント: 対応する「}」を書いてください");
}

#[test]
fn test_balloon_analyze_error_shows_context() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let state = init_with_main("OnBoot => {\n    break\n}\n", &[]);
    let (body, desc) = boot_error_parts(state);
    assert_eq!(body, "\\b[2]\\0パースエラー:\\nmain.mntの2行目（OnBoot内）: ループの外で break を使っています\\e");
    // ルールIDはバルーンには出さず、SSPのエラーログ（ErrorDescription）にだけ出す
    assert_eq!(desc, "main.mntの2行目（OnBoot内）: ループの外で break を使っています [loop-control-outside-loop]");
}

#[test]
fn test_balloon_truncates_but_error_description_has_all() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    // ループ外breakを5件。イベント名順ではなく行番号順に並ぶこと
    let state = init_with_main(
        "ZZZ => {\n    break\n}\nAAA => {\n    break\n}\nMMM => {\n    break\n}\nBBB => {\n    break\n}\nCCC => {\n    break\n}\n",
        &[],
    );
    let (body, desc) = boot_error_parts(state);
    let lines: Vec<&str> = body.split("\\n").collect();
    assert_eq!(lines.len(), 5, "見出し＋3件＋他n件になるべき: {}", body);
    assert!(lines[1].starts_with("main.mntの2行目（ZZZ内）"), "{}", body);
    assert!(lines[2].starts_with("main.mntの5行目（AAA内）"), "{}", body);
    assert!(lines[3].starts_with("main.mntの8行目（MMM内）"), "{}", body);
    assert_eq!(lines[4], "他2件（minato_check で全件を確認できます）\\e");
    assert_eq!(desc.split('\x01').count(), 5, "ErrorDescriptionには全件載るべき: {}", desc);
}

#[test]
fn test_balloon_parse_error_is_single_line_header() {
    let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let state = init_with_main("OnBoot => {\n    let x\n}\n", &[]);
    let (body, desc) = boot_error_parts(state);
    assert!(body.contains("\\nmain.mntの2行目: "), "{}", body);
    assert!(desc.starts_with("main.mntの2行目: "), "{}", desc);
}

#[cfg(test)]
mod charset_tests {
    use super::*;

    #[test]
    fn request_charset_header_is_detected() {
        assert!(request_is_utf8(b"GET SHIORI/3.0\r\nCharset: UTF-8\r\nID: OnBoot\r\n\r\n"));
        assert!(request_is_utf8(b"GET SHIORI/3.0\r\ncharset:utf-8\r\n\r\n"));
        assert!(!request_is_utf8(b"GET SHIORI/3.0\r\nCharset: Shift_JIS\r\n\r\n"));
        // ヘッダが無ければShift_JIS
        assert!(!request_is_utf8(b"GET SHIORI/3.0\r\nID: OnBoot\r\n\r\n"));
        // 空行より後（ヘッダ部の外）は見ない
        assert!(!request_is_utf8(b"GET SHIORI/3.0\r\n\r\nCharset: UTF-8\r\n"));
    }

    #[test]
    fn request_is_decoded_by_its_charset() {
        let utf8 = "GET SHIORI/3.0\r\nCharset: UTF-8\r\nReference0: 湊😀\r\n\r\n";
        assert_eq!(decode_request(utf8.as_bytes()), utf8);

        let sjis = "GET SHIORI/3.0\r\nCharset: Shift_JIS\r\nReference0: 湊\r\n\r\n";
        let (bytes, _, _) = SHIFT_JIS.encode(sjis);
        assert_eq!(decode_request(&bytes), sjis);
    }

    #[test]
    fn utf8_response_keeps_emoji_and_says_utf8() {
        let out = encode_response(&shiori_response("湊😀"), true);
        let s = String::from_utf8(out).unwrap();
        assert!(s.starts_with("SHIORI/3.0 200 OK\r\nCharset: UTF-8\r\n"), "{}", s);
        assert!(s.contains("Value: 湊😀\r\n"), "{}", s);
        assert_eq!(s.matches("Charset:").count(), 1, "{}", s);
    }

    #[test]
    fn shift_jis_response_uses_numeric_references() {
        let out = encode_response(&shiori_response("湊😀"), false);
        let s = SHIFT_JIS.decode(&out).0.into_owned();
        assert!(s.starts_with("SHIORI/3.0 200 OK\r\nCharset: Shift_JIS\r\n"), "{}", s);
        assert!(s.contains("Value: 湊&#128512;\r\n"), "{}", s);
    }

    #[test]
    fn every_response_kind_gets_one_charset_header() {
        let errors = vec![("warning".to_string(), "x".to_string())];
        for r in [
            shiori_response("a"),
            shiori_resource_response("a"),
            shiori_response_with_error("a", &errors),
            not_found_response(),
            error_response("a"),
        ] {
            let s = String::from_utf8(encode_response(&r, true)).unwrap();
            let second_line = s.split("\r\n").nth(1).unwrap();
            assert_eq!(second_line, "Charset: UTF-8", "{}", s);
            assert_eq!(s.matches("Charset:").count(), 1, "{}", s);
        }
    }
}


// ── 自動保存と save_now ──
#[cfg(test)]
mod autosave_tests {
    use super::*;
    use tempfile::TempDir;

    fn ghost(main: &str, save: Option<&str>) -> TempDir {
        let dir = tempfile::tempdir().expect("tempdir作成失敗");
        std::fs::write(dir.path().join("config.toml"), "[characters]\n\"湊\" = \"\\\\0\"\n").unwrap();
        std::fs::create_dir(dir.path().join("talks")).unwrap();
        std::fs::write(dir.path().join("talks").join("main.mnt"), main).unwrap();
        if let Some(s) = save {
            std::fs::write(dir.path().join("save.json"), s).unwrap();
        }
        dir
    }

    fn boot(dir: &Path) {
        let state = init(dir).expect("init失敗");
        *lock_state() = Some(state);
    }

    /// 自動保存の予定時刻を過ぎた状態にする
    fn make_autosave_due(dir: &Path) {
        let mut s = lock_state();
        let cg = &mut s.as_mut().unwrap().codegen;
        cg.saver.start(dir, 1, Instant::now() - Duration::from_secs(2));
    }

    fn send(id: &str, ref3: &str) -> String {
        handle_request(&format!(
            "GET SHIORI/3.0\r\nID: {}\r\nSender: SSP\r\nCharset: UTF-8\r\nReference3: {}\r\n\r\n", id, ref3
        ))
    }

    fn saved(dir: &Path) -> serde_json::Value {
        std::fs::read_to_string(dir.join("save.json")).ok()
            .map(|s| serde_json::from_str(&s).expect("save.jsonが壊れている"))
            .unwrap_or(serde_json::Value::Null)
    }

    #[test]
    fn minute_change_autosaves_even_when_not_talkable() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = ghost("OnBoot => {\n    global save.n = 7\n    湊: a\n}\n", None);
        boot(dir.path());

        send("OnBoot", "");
        // まだ間隔（既定300秒）が過ぎていない
        send("OnMinuteChange", "0");
        assert!(saved(dir.path()).is_null(), "間隔の前に保存している");

        make_autosave_due(dir.path());
        send("OnBoot", "");
        assert!(saved(dir.path()).is_null(), "OnMinuteChange以外で保存している");
        // Reference3が1でない（喋れない）ときも保存し、応答は204のまま
        let res = send("OnMinuteChange", "0");
        assert!(res.contains("204"), "{}", res);
        assert_eq!(saved(dir.path())["save"]["n"], 7.0);
        *lock_state() = None;
    }

    #[test]
    fn failed_load_never_autosaves() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let original = r#"{"save":{"n":42}}"#;
        let dir = ghost("OnBoot {\n    湊: a\n}\n", Some(original));
        boot(dir.path());
        assert!(lock_state().as_ref().unwrap().load_failed);
        {
            let mut s = lock_state();
            let state = s.as_mut().unwrap();
            let far = Instant::now() + Duration::from_secs(100_000);
            state.codegen.saver.autosave(&state.codegen.env.globals, dir.path(), far);
        }
        send("OnBoot", "");
        send("OnMinuteChange", "1");
        assert_eq!(std::fs::read_to_string(dir.path().join("save.json")).unwrap(), original);
        *lock_state() = None;
    }

    #[test]
    fn save_now_writes_at_the_point_of_call() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = ghost(
            "OnBoot => {\n    global save.n = 1\n    save_now()\n    global save.n = 2\n    湊: ${save_now()}/${save_now()}\n    @{\n        save.n = 3\n    }\n}\n",
            None,
        );
        boot(dir.path());
        let res = send("OnBoot", "");
        assert!(res.contains("Value: \\0true/true\\e"), "{}", res);
        assert_eq!(saved(dir.path())["save"]["n"], 2.0, "呼んだ時点の値になっていない");
        assert_eq!(saved(dir.path())["system"]["talk_interval"], 300.0);
        *lock_state() = None;
    }

    #[test]
    fn save_now_is_limited_per_event() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = ghost(
            "OnBoot => {\n    let ok = 0\n    for (let i = 0; i < 12; i++) {\n        global save.n += 1\n        if (save_now()) {\n            ok += 1\n        }\n    }\n    湊: ${ok}\n}\n",
            None,
        );
        boot(dir.path());
        for expected in [10.0, 22.0] {
            let res = send("OnBoot", "");
            assert!(res.contains("Value: \\010\\e"), "{}", res);
            assert!(res.contains("1イベントあたり10回まで"), "警告が出ていない: {}", res);
            // 2回目のイベントでは回数が0に戻っている
            assert_eq!(saved(dir.path())["save"]["n"], expected);
        }
        *lock_state() = None;
    }

    #[test]
    fn save_now_at_top_level_does_not_write() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let original = r#"{"save":{"n":42},"system":{"talk_interval":60}}"#;
        let dir = ghost(
            "global system.talk_interval = 999\nglobal work.r = save_now()\n\nOnBoot => {\n    湊: ${work.r}\n}\n",
            Some(original),
        );
        boot(dir.path());
        assert_eq!(std::fs::read_to_string(dir.path().join("save.json")).unwrap(), original);
        let res = send("OnBoot", "");
        assert!(res.contains("Value: \\0false\\e"), "{}", res);
        assert!(res.contains("読み込み中には使えません"), "{}", res);
        *lock_state() = None;
    }

    #[test]
    fn user_func_named_save_now_wins() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = ghost(
            "func save_now() {\n    return \"自作\"\n}\n\nOnBoot => {\n    global save.n = 1\n    湊: ${save_now()}\n}\n",
            None,
        );
        boot(dir.path());
        let res = send("OnBoot", "");
        assert!(res.contains("Value: \\0自作\\e"), "{}", res);
        assert!(saved(dir.path()).is_null());
        *lock_state() = None;
    }
}
