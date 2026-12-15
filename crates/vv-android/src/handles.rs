//! 句柄表：交给 Java 的只是一个编号（`long`），不是指针。
//!
//! Java 拿着已经关闭的、重复关闭的、或者干脆是乱写的编号来调用时，查不到就什么也不做，
//! 不会解引用野指针。编号从 1 开始递增、永不复用（0 表示“没有会话”）。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// 编号 → 对象。
pub struct HandleTable<T> {
    inner: Mutex<Inner<T>>,
}

struct Inner<T> {
    next: i64,
    map: BTreeMap<i64, Arc<T>>,
}

impl<T> Default for HandleTable<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> HandleTable<T> {
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                next: 1,
                map: BTreeMap::new(),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner<T>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 放进去，返回编号（总是大于 0）。
    pub fn insert(&self, v: T) -> i64 {
        let mut g = self.lock();
        let id = g.next;
        g.next = g.next.checked_add(1).unwrap_or(1).max(1);
        g.map.insert(id, Arc::new(v));
        id
    }

    /// 按编号取（克隆一个引用，取出后不持有表的锁）。编号无效或已移除时为 `None`。
    pub fn get(&self, id: i64) -> Option<Arc<T>> {
        self.lock().map.get(&id).cloned()
    }

    /// 移除。编号无效或已移除时为 `None`（重复关闭是无害的空操作）。
    pub fn remove(&self, id: i64) -> Option<Arc<T>> {
        self.lock().map.remove(&id)
    }

    /// 表里有几个。
    pub fn len(&self) -> usize {
        self.lock().map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_and_double_close_are_harmless() {
        let t: HandleTable<String> = HandleTable::new();
        assert!(t.get(0).is_none());
        assert!(t.get(-5).is_none());
        assert!(t.get(i64::MAX).is_none());
        assert!(t.remove(42).is_none());
        let a = t.insert("甲".into());
        let b = t.insert("乙".into());
        assert!(a > 0 && b > a);
        assert_eq!(t.get(a).as_deref().map(String::as_str), Some("甲"));
        assert_eq!(t.len(), 2);
        // 关闭一次：取出；再关闭：什么也没有。
        assert!(t.remove(a).is_some());
        assert!(t.remove(a).is_none());
        assert!(t.get(a).is_none());
        // 编号不复用。
        let c = t.insert("丙".into());
        assert!(c > b);
        assert_eq!(t.get(b).as_deref().map(String::as_str), Some("乙"));
        assert!(t.remove(b).is_some());
        assert!(t.remove(c).is_some());
        assert!(t.is_empty());
    }

    /// 取出的引用在移除后仍然有效（正在执行的命令不会因为另一个线程关闭会话而用到已释放的对象）。
    #[test]
    fn handle_outlives_removal() {
        let t: HandleTable<Vec<u8>> = HandleTable::new();
        let id = t.insert(vec![1, 2, 3]);
        let held = t.get(id).unwrap();
        assert!(t.remove(id).is_some());
        assert_eq!(*held, vec![1, 2, 3]);
    }

    #[test]
    fn concurrent_use() {
        let t: Arc<HandleTable<u32>> = Arc::new(HandleTable::new());
        let hs: Vec<_> = (0..8)
            .map(|i| {
                let t = t.clone();
                std::thread::spawn(move || {
                    for j in 0..200 {
                        let id = t.insert(i * 1000 + j);
                        assert_eq!(*t.get(id).unwrap(), i * 1000 + j);
                        assert!(t.remove(id).is_some());
                        assert!(t.remove(id).is_none());
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        assert!(t.is_empty());
    }
}
