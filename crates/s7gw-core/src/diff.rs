//! 配置差异比较：**"保存后到底要不要重启进程"**
//!
//! ## 为什么需要它
//!
//! 现场最常见的抱怨是"我在页面上点了一下保存，网关就重启了"——哪怕改的是同一个值。
//! 反过来更糟："我改了 PLC 列表，页面说保存成功，可采集还是老样子"（因为老进程还用老配置）。
//!
//! 所以保存流程必须是：
//!
//! ```text
//! 保存前读一份 AppConfig(before) → 写文件 → 保存后再读一份 AppConfig(after)
//!        │
//!        ├─ diff 为空          → 什么都不做（不重启、不热重启）
//!        ├─ 只改了"热生效键"   → 运行期改标志（如归档开关），也不重启
//!        └─ 其它任何变化       → 需要重启进程（由看门狗/systemd 拉起）
//! ```
//!
//! ## 热生效键白名单为什么这么短
//!
//! 只有**确定运行期能改**的才放进来。宁可让用户重启一次，也不要出现
//! "页面显示改了、其实没生效"这种最难排查的问题。当前只有 `归档使能`
//! （`Archiver` 有运行期开关），其余（采集频率、PLC 列表、端口、主题…）一律算需要重启。

use crate::config::{AppConfig, PlcConfig};

/// 一次配置保存的差异结果
#[derive(Debug, Clone, Default)]
pub struct ConfigDiff {
    /// 值发生变化的标量键（按字母序，便于页面展示）
    pub changed: Vec<String>,
    /// PLC 列表是否变化（增删、改名、换点位表、换 rack/slot、启停）
    pub plcs_changed: bool,
}

/// 改了这些键不需要重启进程：运行期就能生效
pub const HOT_KEYS: &[&str] = &["归档使能"];

impl ConfigDiff {
    /// 完全没有变化
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && !self.plcs_changed
    }

    /// 是否全部落在热生效白名单里（PLC 列表变化永远不算热生效）
    pub fn only_hot(&self) -> bool {
        !self.plcs_changed && self.changed.iter().all(|k| HOT_KEYS.contains(&k.as_str()))
    }

    /// 需要重启整个进程
    pub fn needs_restart(&self) -> bool {
        !self.is_empty() && !self.only_hot()
    }

    /// 给日志/页面用的一句话摘要
    pub fn summary(&self) -> String {
        if self.is_empty() {
            return "无变化".to_string();
        }
        let mut parts = Vec::new();
        if !self.changed.is_empty() {
            parts.push(format!("参数 {} 项（{}）", self.changed.len(), self.changed.join("、")));
        }
        if self.plcs_changed {
            parts.push("PLC 列表".to_string());
        }
        parts.join("，")
    }
}

/// 比较两份配置：标量键值 + PLC 列表
pub fn diff_config(before: &AppConfig, after: &AppConfig) -> ConfigDiff {
    let mut changed: Vec<String> = Vec::new();
    // 两边键集合取并集：新增键、删除键也算变化
    let mut keys: Vec<&str> = before.raw.iter().map(|(k, _)| k.as_str()).collect();
    for (k, _) in &after.raw {
        if !keys.contains(&k.as_str()) {
            keys.push(k);
        }
    }
    for k in keys {
        let old = before.get(k).map(|v| v.trim().to_string()).unwrap_or_default();
        let new = after.get(k).map(|v| v.trim().to_string()).unwrap_or_default();
        if old != new {
            changed.push(k.to_string());
        }
    }
    changed.sort();
    changed.dedup();

    let plcs_changed = !same_plcs(&before.plcs, &after.plcs);
    ConfigDiff { changed, plcs_changed }
}

fn same_plcs(a: &[PlcConfig], b: &[PlcConfig]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).all(|(x, y)| {
        x.ip.eq_ignore_ascii_case(&y.ip)
            && x.mb_id == y.mb_id
            && x.name == y.name
            && x.csv == y.csv
            && x.rack == y.rack
            && x.slot == y.slot
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(raw: &[(&str, &str)], plcs: &[(&str, &str)]) -> AppConfig {
        AppConfig {
            path: "config.ini".into(),
            base_dir: ".".into(),
            plcs: plcs
                .iter()
                .map(|(name, ip)| PlcConfig {
                    ip: ip.to_string(),
                    mb_id: 1,
                    name: name.to_string(),
                    csv: "ztest.csv".into(),
                    rack: 0,
                    slot: 1,
                    protocol: crate::config::Protocol::S7,
                })
                .collect(),
            read_freq: 1.0,
            raw: raw.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        }
    }

    #[test]
    fn same_values_is_empty() {
        let a = cfg(&[("读取频率", "1"), ("MQTT使能", "1")], &[("SR20", "1.1.1.1")]);
        let b = cfg(&[("读取频率", "1 "), ("MQTT使能", "1")], &[("SR20", "1.1.1.1")]);
        let d = diff_config(&a, &b);
        assert!(d.is_empty(), "值没变（含首尾空格）不该算变化: {d:?}");
        assert!(!d.needs_restart());
    }

    #[test]
    fn generic_change_needs_restart() {
        let a = cfg(&[("读取频率", "1")], &[("SR20", "1.1.1.1")]);
        let b = cfg(&[("读取频率", "2")], &[("SR20", "1.1.1.1")]);
        let d = diff_config(&a, &b);
        assert_eq!(d.changed, vec!["读取频率".to_string()]);
        assert!(d.needs_restart());
    }

    #[test]
    fn archive_switch_is_hot() {
        let a = cfg(&[("归档使能", "0")], &[("SR20", "1.1.1.1")]);
        let b = cfg(&[("归档使能", "1")], &[("SR20", "1.1.1.1")]);
        let d = diff_config(&a, &b);
        assert!(d.only_hot());
        assert!(!d.needs_restart());
    }

    #[test]
    fn plc_list_change_needs_restart() {
        let a = cfg(&[], &[("SR20", "1.1.1.1")]);
        let b = cfg(&[], &[("SR20", "1.1.1.1"), ("SR21", "1.1.1.2")]);
        let d = diff_config(&a, &b);
        assert!(d.plcs_changed);
        assert!(d.needs_restart());
    }

    #[test]
    fn new_key_counts_as_change() {
        let a = cfg(&[], &[]);
        let b = cfg(&[("远程密码", "abc")], &[]);
        assert_eq!(diff_config(&a, &b).changed, vec!["远程密码".to_string()]);
    }
}
