//! 以裸指针为键的句柄表（仅服务 CUDA 图形资源注册表，故留在 nvdec）。

/// 以裸指针为键的句柄表（环纹理指针 → `CUgraphicsResource` 等）。
///
/// 纯逻辑：不触碰任何 FFI，注册/注销由调用方在 `get_or_insert_with` / `drain` 的返回值上完成。
/// 线性查找：环只有 4 项，比哈希更快且无分配。
#[derive(Debug)]
pub struct KeyedHandles<H> {
    entries: Vec<(usize, H)>,
}

impl<H> KeyedHandles<H> {
    /// 空表。
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// 表项数。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 取 `key` 对应的句柄；不存在则用 `make` 惰性创建（失败不入表）。
    pub fn get_or_insert_with<E>(
        &mut self,
        key: usize,
        make: impl FnOnce() -> Result<H, E>,
    ) -> Result<&mut H, E> {
        let idx = match self.entries.iter().position(|(k, _)| *k == key) {
            Some(i) => i,
            None => {
                let h = make()?;
                self.entries.push((key, h));
                self.entries.len() - 1
            }
        };
        Ok(&mut self.entries[idx].1)
    }

    /// 取走全部句柄（重建环前 / Drop 时逐个注销）。
    pub fn drain(&mut self) -> Vec<H> {
        self.entries.drain(..).map(|(_, h)| h).collect()
    }
}

impl<H> Default for KeyedHandles<H> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[path = "keyed_handles_tests.rs"]
mod tests;
