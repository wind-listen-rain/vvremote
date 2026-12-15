//! 事件流。

use tokio::sync::mpsc;

/// 事件接收端。调用方应持续读取（内部是无界队列，不读会一直积压）。
#[derive(Debug)]
pub struct EventStream<T> {
    rx: mpsc::UnboundedReceiver<T>,
}

impl<T> EventStream<T> {
    /// 等待下一个事件；会话彻底结束且事件读完后返回 `None`。
    pub async fn recv(&mut self) -> Option<T> {
        self.rx.recv().await
    }

    /// 不等待，取一个已有的事件。
    pub fn try_recv(&mut self) -> Option<T> {
        self.rx.try_recv().ok()
    }
}

/// 事件发送端（内部用）。
#[derive(Debug)]
pub(crate) struct EventSink<T> {
    tx: mpsc::UnboundedSender<T>,
}

impl<T> Clone for EventSink<T> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
        }
    }
}

impl<T> EventSink<T> {
    pub fn emit(&self, e: T) {
        let _ = self.tx.send(e);
    }
}

pub(crate) fn channel<T>() -> (EventSink<T>, EventStream<T>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (EventSink { tx }, EventStream { rx })
}
