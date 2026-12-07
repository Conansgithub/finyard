// 调试构建（cargo test 用的就是它）让 slint! 宏带上元件的类型名和 id，离屏测试才能按名字找元件、量位置。
// 发行版不带：PROFILE 是 release 时什么都不设。宏在 rustc 进程里读这个环境变量。
// ComponentContainer 和 component-factory 是 Slint 的实验特性，编译器只在设了这个环境变量时认（做法 A 靠它）。
// 这个变量 cargo run、cargo test 运行时也带着，所以解释器那边不靠「没设」：plugui.rs 编插件界面时明着把实验特性关掉。
fn main() {
    // scripts/wiring.sh 用发行版量时间，离屏检查照样要按名字找元件：它设 FINYARD_TEST_DEBUG_INFO=1。
    // 正式的发行版（accept.sh、发行）不设，带不上。
    if std::env::var("PROFILE").as_deref() == Ok("debug") || std::env::var("FINYARD_TEST_DEBUG_INFO").as_deref() == Ok("1") {
        println!("cargo:rustc-env=SLINT_EMIT_DEBUG_INFO=1");
    }
    println!("cargo:rerun-if-env-changed=FINYARD_TEST_DEBUG_INFO");
    println!("cargo:rustc-env=SLINT_ENABLE_EXPERIMENTAL_FEATURES=1");
    println!("cargo:rerun-if-changed=build.rs");
}
