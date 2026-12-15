//! 按线路测速结果选画质，以及串流期间按送达率判断线路好坏。
//!
//! 实现已原样搬到共享的 `vv-client` crate（安卓版也用），这里只是在原位置转出，
//! 桌面版其它代码照旧用 `core::quality::…`。说明见 [`vv_client::quality`]。

pub use vv_client::quality::*;
