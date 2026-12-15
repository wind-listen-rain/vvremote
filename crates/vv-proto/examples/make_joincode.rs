//! 给一台已经装好的 vv-server 生成连接码（界面上的“添加设备”做的是同一件事）。
//!
//! 用法：`VV_ACCESS_KEY=<访问密钥> cargo run -p vv-proto --example make_joincode -- [--name 名字] http://主机:7843 [更多地址…]`
//!
//! 访问密钥只从环境变量读，不放在命令行里；连接码里含访问密钥，输出要当作密钥对待。

use vv_proto::joincode::{JoinCode, encode};

fn main() {
    let mut name = None;
    let mut servers = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--name" {
            name = args.next();
        } else {
            servers.push(a);
        }
    }
    let access_key = std::env::var("VV_ACCESS_KEY")
        .ok()
        .filter(|k| !k.is_empty());
    match encode(&JoinCode {
        servers,
        access_key,
        name,
    }) {
        Ok(code) => println!("{code}"),
        Err(e) => {
            eprintln!("生成连接码失败：{e}");
            std::process::exit(1);
        }
    }
}
