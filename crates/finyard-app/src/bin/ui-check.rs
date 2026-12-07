//! 查界面文件守不守 E9 的规矩：`ui-check <文件或目录>…`。用 Slint 自己的语法分析器读成语法树再查，不搜字。
//! 每处违反打一行「文件:行:列 规则 说明」。有违反退出码 1，没有 0，读不了文件 2。
//! `ui-check --dump <文件>` 打出语法树，写规则时看用。
#[path = "../uicheck.rs"]
mod uicheck;
#[path = "../uirules.rs"]
mod uirules;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() == 2 && args[0] == "--dump" {
        let src = std::fs::read_to_string(&args[1]).unwrap_or_else(|e| {
            eprintln!("{}：{e}", args[1]);
            std::process::exit(2)
        });
        print!("{}", uicheck::dump(&src));
        return;
    }
    if args.is_empty() {
        eprintln!("用法：ui-check <文件或目录>…");
        std::process::exit(64);
    }
    let mut files = vec![];
    for a in &args {
        let p = std::path::PathBuf::from(a);
        if p.is_dir() {
            let mut v: Vec<_> = std::fs::read_dir(&p)
                .unwrap_or_else(|e| {
                    eprintln!("{a}：{e}");
                    std::process::exit(2)
                })
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "slint"))
                .collect();
            v.sort();
            files.extend(v);
        } else {
            files.push(p);
        }
    }
    let mut n = 0;
    for f in &files {
        let src = match std::fs::read_to_string(f) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{}：{e}", f.display());
                std::process::exit(2);
            }
        };
        for v in uicheck::check(f, &src) {
            println!("{}:{}:{} {} {}", f.display(), v.line, v.col, v.rule, v.msg);
            n += 1;
        }
    }
    println!("查了 {} 个文件，{n} 处违反", files.len());
    std::process::exit(if n == 0 { 0 } else { 1 });
}
