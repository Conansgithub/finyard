//! 极简智能体核心：一个循环、一个 `bash` 工具、一份模型自己能改的上下文。
//!
//! 做法来自 [microsoft/FreeHand](https://github.com/microsoft/FreeHand)（MIT）：系统提示只描述机制，上下文交给模型自己管，
//! 每轮末尾给一行用量。这里是另写的 Rust 实现，没有用它的代码，也不带它的桌面壳。
//!
//! 入口是 [`agent::Agent`]。没有界面，不认识插件协议；阻塞式的，一个会话用一个线程。
pub mod agent;
pub mod auth;
pub mod bash;
pub mod compact;
pub mod config;
pub mod coord;
pub mod files;
pub mod http;
pub mod meter;
pub mod permit;
pub mod redact;
pub mod stop;
pub mod transcript;
pub mod wire;

use std::sync::Arc;

/// 起子进程、建管道都包在它里面做，一次一个：建好管道到标上「不传给子进程」之间有个空当，
/// 这时别的线程起的子进程会把管道那头带走。插件里别处也起子进程的，传同一把锁进来。
pub type Alone = Arc<dyn Fn(&mut dyn FnMut()) + Send + Sync>;

/// 按字节截，不切开一个字。
pub(crate) fn cut(s: &str, max: usize) -> &str {
    let mut i = max.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    &s[..i]
}

pub(crate) fn random(n: usize) -> Vec<u8> {
    use ring::rand::SecureRandom;
    let mut b = vec![0; n];
    ring::rand::SystemRandom::new().fill(&mut b).expect("系统的随机数一直有");
    b
}

pub(crate) fn random_hex(n: usize) -> String {
    random(n).iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
pub(crate) fn test_alone() -> Alone {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    Arc::new(|f| {
        let _one = stop::lock(&ONE);
        f();
    })
}
