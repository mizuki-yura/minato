// 台本の値が使うメモリと、入れ子の深さの上限を、実際のDLLエントリポイントで検証する。
//
// 使用量はプロセス全体で1つなので、ほかのテストと並列に走らないようこのファイルに分け、
// 1つのテスト関数で直列に実行する。上限が効かないとプロセスごと落ちる。

use std::ffi::c_long;
use std::fs;

use winapi::shared::minwindef::HGLOBAL;
use winapi::um::winbase::{GlobalAlloc, GlobalFree, GMEM_FIXED};

const MEMORY: &str = "メモリが上限（64MB）";
const DEPTH: &str = "入れ子が上限（100段）";

fn alloc(bytes: &[u8]) -> HGLOBAL {
    unsafe {
        let mem = GlobalAlloc(GMEM_FIXED, bytes.len() + 1);
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), mem as *mut u8, bytes.len());
        *(mem as *mut u8).add(bytes.len()) = 0;
        mem
    }
}

/// 台本を読み込み、イベントを順に送って応答を返す。
fn run(main: &str, json: Option<&str>, events: &[&str]) -> Vec<String> {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("ghost").join("master");
    fs::create_dir_all(dir.join("talks")).unwrap();
    fs::write(dir.join("config.toml"), "[characters]\n\"湊\" = \"\\\\0\"\n").unwrap();
    fs::write(dir.join("talks").join("main.mnt"), main).unwrap();
    if let Some(j) = json { fs::write(dir.join("d.json"), j).unwrap(); }
    let path = dir.to_string_lossy().to_string();
    assert_eq!(minato::loadu(alloc(path.as_bytes()), path.len() as c_long), 1);
    let res = events.iter().map(|id| {
        let req = format!("GET SHIORI/3.0\r\nCharset: UTF-8\r\nID: {}\r\n\r\n", id);
        let mut len = req.len() as c_long;
        let out = minato::request(alloc(req.as_bytes()), &mut len);
        let s = unsafe { std::slice::from_raw_parts(out as *const u8, len as usize) }.to_vec();
        unsafe { GlobalFree(out) };
        String::from_utf8(s).unwrap()
    }).collect();
    minato::unload();
    res
}

fn value(res: &str) -> &str {
    res.lines().find_map(|l| l.strip_prefix("Value: \\0")).and_then(|v| v.strip_suffix("\\e")).unwrap_or_else(|| panic!("{}", res))
}

fn boot(body: &str) -> String {
    run(&format!("OnBoot => {{\n{}\n}}\n", body), None, &["OnBoot"]).remove(0)
}

#[test]
fn memory_and_depth_limits() {
    // 倍々の文字列。元の値が残り、続きの文は動き、警告は1回
    let grow_loop = "    let s = \"a\"\n    for (let i = 0; i < 60; i++) {\n        s += s\n    }\n    湊: ${len(s)}";
    let grow_flat = format!("    let s = \"a\"\n{}    湊: ${{len(s)}}", "    s = s + s\n".repeat(60));
    for body in [grow_loop, grow_flat.as_str()] {
        let res = boot(body);
        let n: usize = value(&res).parse().unwrap();
        assert!(n.is_power_of_two() && (1 << 22..=1 << 26).contains(&n), "{}", n);
        assert_eq!(res.matches(MEMORY).count(), 1, "{}", res);
    }

    // 1回で何倍にも膨らむ関数。sは64KB（splitとjson_parseは8MB）で、元の値が残る
    let build = |n: u32, seed: &str| format!("    let s = \"{}\"\n    for (let i = 0; i < {}; i++) {{\n        s += s\n    }}\n", seed, n);
    for (seed, n, expr) in [
        ("a", 16, "replace(s, \"a\", s)"),
        ("a", 16, "replace(s, \"\", s)"),
        ("a", 16, "regex_replace(s, \"a\", s)"),
        ("a", 16, "regex_replace(s, \"a+\", replace(s, \"a\", \"$0\"))"),
        ("a", 16, "join(split(s, \"\"), s)"),
        ("a", 23, "split(s, \"\")"),
        ("a", 23, "regex_split(s, \"a\")"),
        ("1,", 22, "json_parse(\"[\" + s + \"1]\")"),
    ] {
        let res = boot(&format!("{}    s = {}\n    湊: ${{len(s)}}/${{is_str(s)}}", build(n, seed), expr));
        assert_eq!(value(&res), format!("{}/true", seed.len() << n), "{}: {}", expr, res);
        assert_eq!(res.matches(MEMORY).count(), 1, "{}: {}", expr, res);
    }
    // 上限の内側なら、結果は今までどおり
    let res = boot("    湊: ${replace(\"aba\", \"a\", \"xy\")}|${replace(\"ab\", \"\", \"-\")}|${regex_replace(\"a1b22\", \"([a-z])(\\d+)\", \"$2$1$$\")}|${join(split(\"a,b,\", \",\"), \"/\")}|${len(split(\"あいう\", \"\"))}|${join(regex_split(\"a1b2c\", \"\\d\"), \"/\")}|${join([], \",\")}");
    assert_eq!(value(&res), "xybxy|-a-b-|1a$22b$|a/b/|3|a/b/c|");
    assert!(!res.contains("ErrorLevel"), "{}", res);

    // 大きな値を何個もためる形。次のイベントで空にすれば、また動く
    let res = run(
        "OnBoot => {\n    let s = \"a\"\n    for (let i = 0; i < 20; i++) {\n        s += s\n    }\n    for (let i = 0; i < 1000; i++) {\n        global work.m[to_str(i)] = s\n    }\n    湊: ${len(work.m)}\n}\n\nOnClear => {\n    work.m = null\n    let n = 0\n    for (let i = 0; i < 10; i++) {\n        n += 1\n    }\n    湊: ${n}\n}\n",
        None, &["OnBoot", "OnClear", "OnClear"],
    );
    let n: usize = value(&res[0]).parse().unwrap();
    assert!((50..64).contains(&n), "{}", n);
    assert_eq!(res[0].matches(MEMORY).count(), 1, "{}", res[0]);
    assert_eq!(value(&res[2]), "10");
    assert!(!res[2].contains("ErrorLevel"), "{}", res[2]);

    // イベントをまたいで少しずつ増える形
    let res = run("OnBoot => {\n    work.s = (work.s ?? \"a\") + (work.s ?? \"a\")\n    湊: ${len(work.s)}\n}\n", None, &["OnBoot"; 40]);
    assert!(value(&res[39]).parse::<usize>().unwrap() < 1 << 26);
    assert!(res[39].contains(MEMORY), "{}", res[39]);

    // 深い入れ子。ちょうど100段までは入る
    for (init, grow, show) in [
        ("let x = 1", "x = [x]", "x"),
        ("let x = 1", "x = {\"k\": x}", "x"),
        ("global save.x = 1", "global save.x = [save.x]", "save.x"),
    ] {
        let body = |n: u32| format!("    {}\n    for (let i = 0; i < {}; i++) {{\n        {}\n    }}\n    湊: ${{type_of({})}}", init, n, grow, show);
        let res = boot(&body(100));
        assert!(!res.contains("ErrorLevel"), "{}", res);
        let res = boot(&body(100_000));
        assert!(["array", "map"].contains(&value(&res)), "{}", res);
        assert_eq!(res.matches(DEPTH).count(), 1, "{}", res);
    }
    let res = boot("    global work.m = {}\n    for (let i = 0; i < 100000; i++) {\n        work.m[\"k\"] = work.m\n    }\n    湊: a");
    assert!(value(&res) == "a" && res.contains(DEPTH), "{}", res);

    // file_readで読める大きさ（1MB）のJSONは、今までどおり読める
    let json = format!("[{}]", vec!["1"; 500_000].join(","));
    let res = run("OnBoot => {\n    global work.d = json_parse(file_read(\"ghost/master/d.json\"))\n    湊: ${len(work.d)}\n}\n", Some(&json), &["OnBoot"]);
    assert_eq!(value(&res[0]), "500000");
    assert!(!res[0].contains("ErrorLevel"), "{}", res[0]);
}
