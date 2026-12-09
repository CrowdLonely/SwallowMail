//! 固定容量的 LRU 连接池。
//!
//! 旧实现用 `HashMap::keys().next()` 做「淘汰」，而 HashMap 无序，
//! 实际淘汰的是任意一条连接，长连接的账户可能刚取回就被踢掉。
//! 这里用 `VecDeque` 记录访问顺序：队首最久未使用，淘汰永远从队首开始。

use std::collections::{HashMap, VecDeque};

pub struct LruPool<V> {
    capacity: usize,
    entries: HashMap<String, V>,
    order: VecDeque<String>,
}

impl<V> LruPool<V> {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    pub fn contains_key(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    /// 取出连接并标记为最近使用。
    pub fn take(&mut self, key: &str) -> Option<V> {
        let value = self.entries.remove(key)?;
        self.touch(key);
        Some(value)
    }

    /// 放入连接；如果池已满，先淘汰最久未使用的一条。
    pub fn put(&mut self, key: impl Into<String>, value: V) {
        let key = key.into();
        if self.entries.remove(&key).is_some() {
            self.order.retain(|existing| existing != &key);
        }
        while self.entries.len() >= self.capacity {
            let Some(evicted) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&evicted);
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, value);
    }

    pub fn remove(&mut self, key: &str) -> Option<V> {
        self.order.retain(|existing| existing != key);
        self.entries.remove(key)
    }

    fn touch(&mut self, key: &str) {
        self.order.retain(|existing| existing != key);
        self.order.push_back(key.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool_with_values(values: &[(&str, &str)]) -> LruPool<String> {
        let mut pool = LruPool::new(2);
        for (key, value) in values {
            pool.put(*key, (*value).to_string());
        }
        pool
    }

    #[test]
    fn evicts_least_recently_used_entry() {
        let mut pool = pool_with_values(&[("a", "A"), ("b", "B")]);
        // 访问 a 后，b 变成最久未使用
        assert_eq!(pool.take("a").as_deref(), Some("A"));
        pool.put("a", "A".to_string());
        pool.put("c", "C".to_string());

        assert_eq!(pool.len(), 2);
        assert!(pool.contains_key("a"));
        assert!(!pool.contains_key("b"), "b 最久未使用，应被淘汰");
        assert!(pool.contains_key("c"));
    }

    #[test]
    fn replacing_key_keeps_single_entry_and_moves_to_back() {
        let mut pool = pool_with_values(&[("a", "A"), ("b", "B")]);
        pool.put("a", "A2".to_string());
        pool.put("c", "C".to_string());

        assert_eq!(pool.len(), 2);
        assert!(pool.contains_key("a"));
        assert!(!pool.contains_key("b"));
        assert_eq!(pool.take("a").as_deref(), Some("A2"));
    }

    #[test]
    fn remove_updates_order() {
        let mut pool = pool_with_values(&[("a", "A"), ("b", "B")]);
        assert!(!pool.is_empty());
        assert_eq!(pool.remove("a").as_deref(), Some("A"));
        pool.put("c", "C".to_string());
        // 访问 b 后 c 变成最久未使用；b 放回队尾后，插入 d 应淘汰 c
        assert_eq!(pool.take("b").as_deref(), Some("B"));
        pool.put("b", "B".to_string());
        pool.put("d", "D".to_string());

        assert_eq!(pool.len(), 2);
        assert!(pool.contains_key("b"));
        assert!(pool.contains_key("d"));
        assert!(!pool.contains_key("c"), "c 比 b/d 更久未使用");
    }

    #[test]
    fn capacity_is_at_least_one() {
        let mut pool = LruPool::new(0);
        pool.put("a", 1);
        pool.put("b", 2);
        assert_eq!(pool.len(), 1);
        assert_eq!(pool.take("b"), Some(2));
    }
}
