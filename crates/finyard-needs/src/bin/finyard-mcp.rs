//! 协调工具桥：标准输入输出上的 MCP 服务。提供方起外部代理时挂上它，给两个环境变量
//! （`FINYARD_COORD_TOKEN`、`FINYARD_COORD_ENDPOINT`，取自 `coord_env`）。做的事都在 [`finyard_needs::mcp`]。
use finyard_needs::mcp::{Link, serve};

fn main() {
    let link = Link::from_env();
    // 输入读到头（代理退了）就退出
    if let Err(e) = serve(&mut std::io::stdin().lock(), &mut std::io::stdout().lock(), &link) {
        eprintln!("finyard-mcp：{e}");
        std::process::exit(1);
    }
}
