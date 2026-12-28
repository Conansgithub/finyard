//! 检查用的 finyard-ssh：带 testhooks 编（密码存进文件不碰钥匙串，空着断开的时间可改）。
fn main() {
    finyard_ssh::run();
}
