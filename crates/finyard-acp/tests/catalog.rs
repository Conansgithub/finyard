//! W1 核心离线验收：零一等公民、三源平等接入、4 个管理方法（`catalog`/`refresh_catalog`/`install_backend`/`configure_backend`）、
//! 本地 Mock HTTP 安全校验安装、原子写盘持久化、以及热重载期间运行中会话零中断与 `host.coord/watch` 同步。
mod common;
use common::*;
use finyard_acp::proc;
use finyard_acp::registry::{self, Limits, REGISTRY_URL, RegistryFetcher, platforms, sha256_hex};
use finyard_plugin::agent::InfoExt;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn exe(p: &Path, body: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
    fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
}

/// 写一个返回固定 `PATH` 的假登录 shell 脚本。
fn fake_login_shell(dir: &Path, path_value: &str) -> PathBuf {
    let sh = dir.join("login-shell");
    exe(&sh, &format!("#!/bin/sh\nPATH={path_value}\neval \"$4\"\n"));
    sh
}

/// 生成 ustar tar（支持自定义类型字节，用来构造普通文件、`..` 路径穿越与软链接包）。
fn make_tar(entries: &[(&str, u8, u32, &[u8])]) -> Vec<u8> {
    let mut out = vec![];
    for &(name, kind, mode, body) in entries {
        let mut h = [0u8; 512];
        let nb = name.as_bytes();
        h[..nb.len()].copy_from_slice(nb);
        h[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
        h[108..116].copy_from_slice(b"0000000\0");
        h[116..124].copy_from_slice(b"0000000\0");
        h[124..136].copy_from_slice(format!("{:011o}\0", body.len()).as_bytes());
        h[136..148].copy_from_slice(b"00000000000\0");
        h[148..156].fill(b' ');
        h[156] = kind;
        if kind == b'2' {
            let link = b"/etc/passwd";
            h[157..157 + link.len()].copy_from_slice(link);
        }
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        let sum: u64 = h.iter().map(|&b| b as u64).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(body);
        let pad = (512 - body.len() % 512) % 512;
        out.resize(out.len() + pad, 0);
    }
    out.resize(out.len() + 1024, 0);
    out
}

fn gzip_bytes(b: &[u8]) -> Vec<u8> {
    let mut c = proc::alone(|| Command::new("/usr/bin/gzip").arg("-c").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()).unwrap();
    let mut stdin = c.stdin.take().unwrap();
    let data = b.to_vec();
    let w = std::thread::spawn(move || stdin.write_all(&data).unwrap());
    let mut out = vec![];
    c.stdout.take().unwrap().read_to_end(&mut out).unwrap();
    w.join().unwrap();
    assert!(c.wait().unwrap().success());
    out
}

fn sha(b: &[u8]) -> String {
    sha256_hex(&mut &b[..]).unwrap()
}

/// 离线本地 Mock HTTP 服务器：绑定 `127.0.0.1:0`，记录收到的路径计数并回传预置路由字节。
struct MockHttpServer {
    addr: String,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockHttpServer {
    fn start(routes: HashMap<String, Vec<u8>>) -> MockHttpServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (h2, s2) = (hits.clone(), stop.clone());
        let handle = std::thread::spawn(move || {
            while !s2.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
                        h2.fetch_add(1, Ordering::SeqCst);
                        match routes.get(path) {
                            Some(body) => {
                                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                                let _ = stream.write_all(head.as_bytes());
                                let _ = stream.write_all(body);
                            }
                            None => {
                                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        MockHttpServer {
            addr,
            hits,
            stop,
            handle: Some(handle),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(&self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// 将注册表里的 `https://` 路径透明转发到本机 Mock HTTP 服务器（不放宽生产 `https_ok` 校验）。
struct LocalHttpFetcher {
    addr: String,
}

impl RegistryFetcher for LocalHttpFetcher {
    fn fetch(&self, url: &str, mut to: &File, _max: Limits) -> Result<(), String> {
        let path = if url == REGISTRY_URL {
            "/registry.json".to_string()
        } else {
            let rest = url.strip_prefix("https://").ok_or_else(|| format!("非法非 https 地址：{url}"))?;
            match rest.find('/') {
                Some(i) => rest[i..].to_string(),
                None => "/".to_string(),
            }
        };
        let mut stream = TcpStream::connect(&self.addr).map_err(|e| format!("连不上本地 mock：{e}"))?;
        let req = format!("GET {path} HTTP/1.1\r\nHost: mock.local\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
        let mut resp = vec![];
        stream.read_to_end(&mut resp).map_err(|e| e.to_string())?;
        let sep = resp.windows(4).position(|w| w == b"\r\n\r\n").ok_or("本地 mock HTTP 响应不完整")?;
        let status_line = String::from_utf8_lossy(&resp[..sep]);
        if !status_line.starts_with("HTTP/1.1 200") {
            return Err(format!("HTTP 错误：{}", status_line.lines().next().unwrap_or("")));
        }
        to.write_all(&resp[sep + 4..]).map_err(|e| e.to_string())
    }
}

// ───────────── 1. 空环境启动：零隐式默认，freehand 在末尾

#[test]
fn empty_env_has_no_default_and_rejects_implicit_start() {
    let dir = tmp("w1-empty");
    let shell = fake_login_shell(&dir, "/nonexistent-finyard");
    let h = H::catalog(dir, quick(), Some(shell), None, None);
    // 等待登录 PATH 探测完成
    h.wait(5000, "path_ready", || {
        let cat = h.ok("catalog", json!({}));
        (cat["path_ready"] == true).then_some(cat)
    });
    h.sub(1, "sessions", json!({"since": 0})).unwrap();
    let cat = h.ok("catalog", json!({}));
    assert_eq!(cat["default_backend"], Value::Null, "空环境严禁设置默认代理");
    assert_eq!(cat["active_count"], 1, "仅末尾兜底 freehand 处于启用");
    let items = cat["items"].as_array().unwrap();
    let last = items.last().unwrap();
    assert_eq!(last["name"], "freehand");
    assert_eq!(last["source"], "builtin_fallback");
    assert_eq!(last["is_default"], false);
    assert_eq!(last["enabled"], true);

    let info = h.wait(2000, "info", || h.events(1).into_iter().rfind(|e| e.0 == "info")).1;
    let ext = InfoExt::from_info(&info);
    assert_eq!(ext.backends, ["freehand"]);
    assert_eq!(ext.default_backend, None);
    assert!(info.get("default_backend").is_none(), "未设默认时省略字段向后兼容：{info}");

    // 未指定 backend 发起对话：必须返回稳定错误码 no_default_backend 与中文引导
    let e = h.call("start", json!({"cwd": h.cwd, "text": "你好"})).unwrap_err();
    assert_eq!(e.code, "no_default_backend", "{e:?}");
    assert!(e.text.contains("尚未设置默认代理") && e.text.contains("freehand"), "{e:?}");

    // 显式指定 freehand 仍可直接建会话（不会误报 no_default_backend）
    let started = h.ok("start", json!({"cwd": h.cwd, "text": "你好", "backend": "freehand"}));
    assert!(started["conv"].is_string());
}

// ───────────── 2. 假登录 PATH 自动探测：平等、零特权排序、过滤 NOT_AGENTS

#[test]
fn login_path_detection_is_equal_and_filters_not_agents() {
    let dir = tmp("w1-path");
    let bin = dir.join("fake-path");
    let stub = format!(
        "#!/bin/sh\nexec '{}' --fake-state '{}' --fake-log '{}' \"$@\"\n",
        fake().display(),
        dir.join("state").display(),
        dir.join("fake.log").display()
    );
    // 故意按非字母序放多个 ACP CLI + 解释器干扰项
    for name in ["pi-acp", "codex-acp", "agy", "node", "python", "python3", "sh"] {
        exe(&bin.join(name), &stub);
    }
    let shell = fake_login_shell(&dir, &bin.display().to_string());
    let watched: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let w2 = watched.clone();
    let on_backends = Arc::new(move |names: Vec<String>| w2.lock().unwrap().push(names));
    let h = H::catalog(dir, quick(), Some(shell), None, Some(on_backends));

    let cat = h.wait(5000, "path_ready", || {
        let c = h.ok("catalog", json!({}));
        (c["path_ready"] == true).then_some(c)
    });
    assert_eq!(cat["default_backend"], Value::Null, "多代理探测也不自动占默认");
    assert_eq!(cat["active_count"], 4);

    // 核对 watch 回调收到的活跃顺序：零特权字典序，freehand 置底，解释器被过滤
    let last_watch = watched.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last_watch, ["agy", "codex-acp", "pi-acp", "freehand"]);
    for bad in ["node", "python", "python3", "sh"] {
        assert!(!last_watch.iter().any(|x| x == bad), "误把解释器 {bad} 认成代理");
    }

    // 未设默认仍报 no_default_backend；显式指定任意探测到的代理都能正常对话
    assert_eq!(h.code("start", json!({"cwd": h.cwd, "text": "无默认"})), "no_default_backend");
    for id in ["pi-acp", "codex-acp"] {
        let c = h.start_with(&format!("测试 {id}"), json!({"backend": id}));
        let items = h.wait_turns(&c, 1);
        assert_eq!(texts(&items), [format!("echo: 测试 {id}")]);
        assert_eq!(h.summary(&c)["backend"], id);
    }
}

// ───────────── 3. 离线本地 Mock HTTP 刷新与安全校验安装

#[test]
fn mock_http_refresh_and_install_with_security_guards() {
    let dir = tmp("w1-http");
    let shell = fake_login_shell(&dir, "/nonexistent-finyard");
    let plat = platforms()[0].clone();

    let script = format!(
        "#!/bin/sh\nexec '{}' --fake-state '{}' --fake-log '{}' \"$@\"\n",
        fake().display(),
        dir.join("state").display(),
        dir.join("fake.log").display()
    );
    let good_pkg = gzip_bytes(&make_tar(&[("good-bin", b'0', 0o755, script.as_bytes())]));
    let bad_sha_pkg = gzip_bytes(&make_tar(&[("tampered-bin", b'0', 0o755, b"#!/bin/sh\n")]));
    let traversal_pkg = gzip_bytes(&make_tar(&[
        ("../escaped-evil", b'0', 0o755, b"evil"),
        ("traversal-bin", b'0', 0o755, b"#!/bin/sh\n"),
    ]));
    let symlink_pkg = gzip_bytes(&make_tar(&[("evil-link", b'2', 0o777, b""), ("symlink-bin", b'0', 0o755, b"#!/bin/sh\n")]));

    let registry_doc = json!({
        "version": "1.0.0",
        "agents": [
            {
                "id": "good-bin",
                "name": "Good Bin",
                "version": "1.0.0",
                "description": "合法校验包",
                "distribution": {
                    "binary": {
                        &plat: {
                            "archive": "https://mock.finyard.test/good.tar.gz",
                            "cmd": "./good-bin",
                            "sha256": sha(&good_pkg)
                        }
                    }
                }
            },
            {
                "id": "tampered-bin",
                "name": "Tampered Bin",
                "version": "1.0.0",
                "distribution": {
                    "binary": {
                        &plat: {
                            "archive": "https://mock.finyard.test/tampered.tar.gz",
                            "cmd": "./tampered-bin",
                            "sha256": "0".repeat(64)
                        }
                    }
                }
            },
            {
                "id": "traversal-bin",
                "name": "Traversal Bin",
                "version": "1.0.0",
                "distribution": {
                    "binary": {
                        &plat: {
                            "archive": "https://mock.finyard.test/traversal.tar.gz",
                            "cmd": "./traversal-bin",
                            "sha256": sha(&traversal_pkg)
                        }
                    }
                }
            },
            {
                "id": "symlink-bin",
                "name": "Symlink Bin",
                "version": "1.0.0",
                "distribution": {
                    "binary": {
                        &plat: {
                            "archive": "https://mock.finyard.test/symlink.tar.gz",
                            "cmd": "./symlink-bin",
                            "sha256": sha(&symlink_pkg)
                        }
                    }
                }
            },
            {
                "id": "npx-only",
                "name": "Npx Only",
                "version": "1.0.0",
                "distribution": {
                    "npx": {"package": "@mock/npx-only@1.0.0"}
                }
            }
        ]
    });

    let mut routes = HashMap::new();
    routes.insert("/registry.json".into(), registry_doc.to_string().into_bytes());
    routes.insert("/good.tar.gz".into(), good_pkg);
    routes.insert("/tampered.tar.gz".into(), bad_sha_pkg);
    routes.insert("/traversal.tar.gz".into(), traversal_pkg);
    routes.insert("/symlink.tar.gz".into(), symlink_pkg);
    let srv = MockHttpServer::start(routes);

    let watched: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let w2 = watched.clone();
    let on_backends = Arc::new(move |names: Vec<String>| w2.lock().unwrap().push(names));
    let fetcher = Arc::new(LocalHttpFetcher { addr: srv.addr.clone() });
    let h = H::catalog(dir.clone(), quick(), Some(shell), Some(fetcher), Some(on_backends));
    h.sub(1, "sessions", json!({"since": 0})).unwrap();

    // 默认绝不联网；fetch_registry = false 也不联网
    let r0 = h.ok("refresh_catalog", json!({"fetch_registry": false}));
    assert_eq!(r0["fetched_registry"], false);
    assert_eq!(srv.hits(), 0, "未显式请求时严禁联网");

    // 显式刷新官方注册表：从本机 Mock HTTP 拉取并写盘
    let r1 = h.ok("refresh_catalog", json!({"fetch_registry": true}));
    assert_eq!(r1["fetched_registry"], true);
    assert_eq!(srv.hits(), 1);
    assert!(r1["catalog"]["registry_cached_at"].is_u64());
    assert!(dir.join("data/registry-cache.json").is_file());

    // 未点名的 npx 项绝不自动进入活跃 backends（防暴露给跨代理 assign）
    let cat = &r1["catalog"];
    assert_eq!(cat["active_count"], 1, "未安装的注册表项和 npx 项都不自动启用");
    let npx_item = cat["items"].as_array().unwrap().iter().find(|i| i["name"] == "npx-only").unwrap();
    assert_eq!((&npx_item["installed"], &npx_item["enabled"]), (&json!(false), &json!(false)));

    // (a) SHA-256 匹配：安装成功、自动热重载并同步 host.coord/watch 与 info
    let inst = h.ok("install_backend", json!({"id": "good-bin"}));
    assert_eq!(inst["id"], "good-bin");
    let bin_path = PathBuf::from(inst["bin_path"].as_str().unwrap());
    assert!(bin_path.is_file());
    assert_eq!(watched.lock().unwrap().last().unwrap(), &vec!["good-bin".to_string(), "freehand".to_string()]);
    let info = h.wait(2000, "info 热更新", || {
        h.events(1)
            .into_iter()
            .rfind(|e| e.0 == "info")
            .filter(|e| e.1["backends"] == json!(["good-bin", "freehand"]))
    });
    assert_eq!(info.1["backends"], json!(["good-bin", "freehand"]));

    // 刚装好的 good-bin 立即就能发起对话
    let c = h.start_with("安装即用", json!({"backend": "good-bin"}));
    assert_eq!(texts(&h.wait_turns(&c, 1)), ["echo: 安装即用"]);

    // (b) SHA-256 篡改拦截
    let e_sha = h.call("install_backend", json!({"id": "tampered-bin"})).unwrap_err();
    assert_eq!(e_sha.code, "install_failed");
    assert!(e_sha.text.contains("sha256"), "{e_sha:?}");
    assert!(!dir.join("data/bin/tampered-bin/1.0.0").exists());

    // (c) `..` 路径穿越拦截
    let e_trav = h.call("install_backend", json!({"id": "traversal-bin"})).unwrap_err();
    assert_eq!(e_trav.code, "install_failed");
    assert!(e_trav.text.contains("目录外面"), "{e_trav:?}");
    assert!(!dir.join("data/escaped-evil").exists());
    assert!(!dir.join("data/bin/traversal-bin/1.0.0").exists());

    // (d) 软链接拦截
    let e_sym = h.call("install_backend", json!({"id": "symlink-bin"})).unwrap_err();
    assert_eq!(e_sym.code, "install_failed");
    assert!(e_sym.text.contains("链接"), "{e_sym:?}");
    assert!(!dir.join("data/bin/symlink-bin/1.0.0").exists());
}

// ───────────── 4. configure_backend 全操作 + 重启持久化 + 热重载零中断 + 旧版兼容

#[test]
fn configure_backend_persistence_and_hot_reload_without_interrupting_live_session() {
    let dir = tmp("w1-cfg");
    let shell = fake_login_shell(&dir, "/nonexistent-finyard");
    let watched: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let w2 = watched.clone();
    let on_backends = Arc::new(move |names: Vec<String>| w2.lock().unwrap().push(names));
    let h = H::catalog(dir.clone(), quick(), Some(shell.clone()), None, Some(on_backends));
    h.sub(1, "sessions", json!({"since": 0})).unwrap();
    h.wait(5000, "path_ready", || {
        let c = h.ok("catalog", json!({}));
        (c["path_ready"] == true).then_some(c)
    });

    // 安全校验拦截：危险环境变量与相对路径
    for bad in [
        json!({"op": "upsert_custom", "id": "evil", "command": fake(), "env": {"DYLD_INSERT_LIBRARIES": "/tmp/x.dylib"}}),
        json!({"op": "upsert_custom", "id": "evil", "command": fake(), "env": {"FINYARD_DATA_DIR": "/tmp/x"}}),
        json!({"op": "upsert_custom", "id": "evil", "command": fake(), "env": {"PATH": "/tmp"}}),
        json!({"op": "upsert_custom", "id": "evil", "command": "./relative-bin"}),
        json!({"op": "set_default", "id": "nonexistent"}),
    ] {
        let e = h.call("configure_backend", bad.clone()).unwrap_err();
        assert!(matches!(e.code.as_str(), "bad_args" | "not_found"), "{bad}: {e:?}");
    }

    let args = json!(["--fake-state", dir.join("state"), "--fake-log", dir.join("fake.log")]);
    // 新增 alpha、beta 并把 alpha 设为默认
    h.ok(
        "configure_backend",
        json!({"op": "upsert_custom", "id": "alpha", "name": "Alpha", "command": fake(), "args": args}),
    );
    h.ok(
        "configure_backend",
        json!({"op": "upsert_custom", "id": "beta", "name": "Beta", "command": fake(), "args": args}),
    );
    let r_def = h.ok("configure_backend", json!({"op": "set_default", "id": "alpha"}));
    assert_eq!(r_def["default_backend"], "alpha");
    assert_eq!(
        watched.lock().unwrap().last().unwrap(),
        &vec!["alpha".to_string(), "beta".to_string(), "freehand".to_string()]
    );

    // 缺省 backend 启动长会话（自动走 alpha）
    let conv = h.start("fake:hang");
    h.wait_item(&conv, |i| i["kind"] == "tool");
    assert_eq!(h.summary(&conv)["backend"], "alpha");
    let pids_before = h.agents();
    assert_eq!(pids_before.len(), 1);
    let live_pid = pids_before[0];

    // 热重载期间：改配置、增删其他代理、停用 freehand、切默认、刷新目录 —— 已运行会话绝不中断
    h.ok(
        "configure_backend",
        json!({"op": "upsert_custom", "id": "gamma", "name": "Gamma", "command": fake(), "args": args}),
    );
    let r_off_fb = h.ok("configure_backend", json!({"op": "set_enabled", "id": "freehand", "enabled": false}));
    assert_eq!(r_off_fb["cleared_default"], false);
    h.ok("configure_backend", json!({"op": "set_default", "id": "beta"}));
    h.ok("refresh_catalog", json!({"fetch_registry": false}));

    // 核验运行中会话的代理 PID 依然活着且同一个进程，打断后再发一句无缝继续
    assert_eq!(h.agents(), vec![live_pid], "热重载严禁杀掉运行中旧会话");
    h.ok("interrupt", json!({"conv": conv}));
    h.wait_turns(&conv, 1);
    h.send(&conv, "热重载后继续");
    let items = h.wait_turns(&conv, 2);
    assert_eq!(*texts(&items).last().unwrap(), "echo: 热重载后继续");
    assert_eq!(h.agents(), vec![live_pid], "仍是原进程，零重启零中断");

    // 停用当前默认代理 beta -> 自动清空 default_backend
    let r_dis = h.ok("configure_backend", json!({"op": "set_enabled", "id": "beta", "enabled": false}));
    assert_eq!(r_dis["cleared_default"], true);
    assert_eq!(r_dis["default_backend"], Value::Null);
    assert_eq!(h.code("start", json!({"cwd": h.cwd, "text": "无默认"})), "no_default_backend");

    // 删除当前默认代理 gamma -> 自动清空 default_backend
    h.ok("configure_backend", json!({"op": "set_default", "id": "gamma"}));
    let r_rm = h.ok("configure_backend", json!({"op": "remove_custom", "id": "gamma"}));
    assert_eq!(r_rm["cleared_default"], true);
    assert_eq!(r_rm["default_backend"], Value::Null);

    // 先给 alpha 写入含密钥的环境变量，再编辑并传 preserve_env=true 但省略 env，验证原有密钥键被保留且回包不泄密值
    h.ok(
        "configure_backend",
        json!({
            "op": "upsert_custom",
            "id": "alpha",
            "name": "Alpha",
            "command": fake(),
            "args": ["--fake-state", dir.join("state"), "--fake-log", dir.join("fake.log")],
            "env": { "CUSTOM_TOKEN": "secret-val" }
        }),
    );
    let r_edit = h.ok(
        "configure_backend",
        json!({
            "op": "upsert_custom",
            "id": "alpha",
            "name": "Alpha Renamed",
            "command": fake(),
            "args": ["--fake-state", dir.join("state"), "--fake-log", dir.join("fake.log")],
            "preserve_env": true
        }),
    );
    let alpha_item = r_edit["catalog"]["items"].as_array().unwrap().iter().find(|i| i["id"] == "alpha").unwrap();
    assert_eq!(alpha_item["title"], "Alpha Renamed");
    assert_eq!(alpha_item["custom"]["env_keys"], json!(["CUSTOM_TOKEN"]));
    assert!(!r_edit.to_string().contains("secret-val"), "catalog 回包绝不能泄露密钥值");

    h.ok("configure_backend", json!({"op": "set_default", "id": "alpha"}));
    assert_eq!(watched.lock().unwrap().last().unwrap(), &vec!["alpha".to_string()]);
    let latest_info = h.wait(2000, "info 同步", || {
        h.events(1)
            .into_iter()
            .rfind(|e| e.0 == "info")
            .filter(|e| e.1["default_backend"] == "alpha" && e.1["backends"] == json!(["alpha"]))
    });
    assert_eq!(latest_info.1["default_backend"], "alpha");

    // 重启引擎：持久化完整恢复
    let saved_dir = h.stop_keeping();
    let h2 = H::catalog(saved_dir.clone(), quick(), Some(shell), None, None);
    let cat2 = h2.wait(5000, "重启后 path_ready", || {
        let c = h2.ok("catalog", json!({}));
        (c["path_ready"] == true).then_some(c)
    });
    assert_eq!(cat2["default_backend"], "alpha");
    assert_eq!(cat2["active_count"], 1);
    let fb = cat2["items"].as_array().unwrap().iter().find(|i| i["name"] == "freehand").unwrap();
    assert_eq!(fb["enabled"], false);
    let c2 = h2.start("重启后继续走默认");
    assert_eq!(texts(&h2.wait_turns(&c2, 1)), ["echo: 重启后继续走默认"]);
    assert_eq!(h2.summary(&c2)["backend"], "alpha");
    drop(h2);

    // 验证向后兼容旧版无 default_backend 的 agents.json：不报错且 default_backend == None
    let legacy_dir = tmp("w1-legacy");
    fs::create_dir_all(legacy_dir.join("data")).unwrap();
    fs::write(
        legacy_dir.join("data/agents.json"),
        json!({"agents": [{"id": "legacy", "command": fake()}]}).to_string(),
    )
    .unwrap();
    let legacy_sh = fake_login_shell(&legacy_dir, "/nonexistent-finyard");
    let h3 = H::catalog(legacy_dir, quick(), Some(legacy_sh), None, None);
    let cat3 = h3.wait(5000, "legacy ready", || {
        let c = h3.ok("catalog", json!({}));
        (c["path_ready"] == true).then_some(c)
    });
    assert_eq!(cat3["default_backend"], Value::Null);
    assert_eq!(cat3["active_count"], 2);
    assert!(h3.log_lines("用不了").is_empty(), "读旧版 agents.json 不得报错");
    let _ = Instant::now();
    let _ = registry::AGENTS;
}
