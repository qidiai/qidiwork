//! 会话登记持久化(k3 M3 审计登记:M3 只做进程内恢复,GUI 自身重启
//! 即丢;本模块把会话清单落盘,启动/recover 时可续接)。
//!
//! 存储:`<app_data_dir>/sessions.json`,原子写(临时文件 + rename)。
//! 只存 {session_id, cwd}——对话内容仍由 agent 侧 `~/.qidi/sessions`
//! 持有,GUI 重启后经 `agent_recover` → session/load 续接。
//!
//! 并发安全(T4b,审计 C15):所有公共写入口(upsert/remove/set_title/
//! clear/delete)先取 `<sessions.json>.lock` 跨进程排他锁(fs2),锁内完成
//! 读-改-写并原子写回,串行化 GUI 实例间对登记簿的改写。读入口
//! [`load_sessions`] 不取锁(原子 rename 保证读侧永远看到完整文件)。
//! 与 settings.rs 相同,内核/TUI 等非合作写者不取该锁——但登记簿只由
//! GUI 写(agent 侧不落盘 sessions.json),故无跨写者残余风险。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fs2::FileExt;
use serde::{Deserialize, Serialize};

/// 单条持久化会话记录。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedSession {
    pub session_id: String,
    pub cwd: String,
    /// 会话标题(首条任务截断,前端在首条 prompt 后回写)。
    /// 旧版 sessions.json 无此字段,serde default 保持可读。
    #[serde(default)]
    pub title: Option<String>,
    /// 绑定的办公任务工作区名(session/new|load 的 `office_task`,即产物
    /// 登记 card.py 的 `--task` 归属)。旧版 sessions.json 无此字段,
    /// serde default 保持可读。
    #[serde(default)]
    pub task: Option<String>,
}

/// 读全部持久化会话。
///
/// 错误语义(T4b,审计 C15):仅文件 `NotFound` 返回空列表;其他 IO 错误
/// (如 `sessions.json` 是目录)原样上抛——调用方据此中止写回,绝不把
/// 读失败误当"空登记簿"。JSON 损坏时改名留证并返回 `InvalidData`。
pub fn load_sessions(dir: &Path) -> Result<Vec<PersistedSession>, std::io::Error> {
    let path = dir.join("sessions.json");
    let raw = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    match serde_json::from_str::<Vec<PersistedSession>>(&raw) {
        Ok(list) => Ok(list),
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "sessions.json 损坏,改名留证并返回错误");
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let _ = std::fs::rename(&path, dir.join(format!("sessions.json.corrupt-{stamp}")));
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("sessions.json 解析失败: {e}"),
            ))
        }
    }
}

/// `<sessions.json>.lock` 路径(持久锁文件,与登记簿同目录)。
fn lock_path(dir: &Path) -> PathBuf {
    dir.join("sessions.json.lock")
}

/// 跨进程排他锁的 RAII 持有者(fs2)。锁文件持久保留(Drop 时仅释放,不删除)。
struct SessionsLock {
    file: std::fs::File,
}

impl SessionsLock {
    fn acquire(dir: &Path) -> std::io::Result<SessionsLock> {
        std::fs::create_dir_all(dir)?;
        let lp = lock_path(dir);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lp)?;
        file.lock_exclusive()?;
        Ok(SessionsLock { file })
    }
}

impl Drop for SessionsLock {
    fn drop(&mut self) {
        // 显式调用 fs2::FileExt::unlock(而非 std 1.89+ 的固有 File::unlock),
        // 保证与 lock_exclusive(同 trait)配对;MSRV 1.85 下也一致。
        if let Err(e) = FileExt::unlock(&self.file) {
            tracing::warn!(error = %e, "释放会话登记锁失败");
        }
    }
}

/// 全量覆盖写(私有;调用方必须已持锁):原子写 = 唯一临时文件 + 持久化
/// rename。临时文件 pid+原子序号,`create_new(true)` 防撞名。
fn save_sessions_unlocked(dir: &Path, sessions: &[PersistedSession]) -> std::io::Result<()> {
    let path = dir.join("sessions.json");
    let json = serde_json::to_string_pretty(sessions).unwrap_or_else(|_| "[]".to_string());
    let mut owned_tmp: Option<PathBuf> = None;
    for _ in 0..64 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!("sessions.json.tmp.{}-{seq}", std::process::id()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        match opts.open(&tmp) {
            Ok(mut f) => {
                owned_tmp = Some(tmp.clone());
                if let Err(e) = f.write_all(json.as_bytes()) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(e);
                }
                // 落盘前刷盘(k3 M4 审计 §5:防断电零字节),错误上抛
                if let Err(e) = f.sync_all() {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(e);
                }
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let Some(tmp) = owned_tmp else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "无法创建唯一临时文件(重试耗尽)",
        ));
    };
    std::fs::rename(&tmp, &path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// 临时文件唯一序号(进程内原子递增;pid 已保证跨进程不撞)。
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 锁内读改写通用助手:取锁 → load_sessions(读失败原样上抛,不吞) →
/// 闭包改内存 → save_sessions_unlocked 原子写回。
fn locked_read_modify_write<F>(dir: &Path, f: F) -> std::io::Result<()>
where
    F: FnOnce(&mut Vec<PersistedSession>) -> std::io::Result<()>,
{
    let _lock = SessionsLock::acquire(dir)?;
    let mut list = load_sessions(dir)?;
    f(&mut list)?;
    save_sessions_unlocked(dir, &list)
}

/// 追加一条(去重按 session_id:重复加载不产生重复行)。公共写入口,锁内完成读改写。
pub fn upsert_session(dir: &Path, session: PersistedSession) -> std::io::Result<()> {
    locked_read_modify_write(dir, |list| {
        list.retain(|s| s.session_id != session.session_id);
        list.push(session);
        Ok(())
    })
}

/// 移除一条(用户关闭会话时)。公共写入口,锁内完成读改写。
pub fn remove_session(dir: &Path, session_id: &str) -> std::io::Result<()> {
    let session_id = session_id.to_string();
    locked_read_modify_write(dir, |list| {
        list.retain(|s| s.session_id != session_id);
        Ok(())
    })
}

/// 清空登记簿(公共写入口,锁内完成)。archive=true 时先把原登记簿改名
/// 留档(sessions-archive-<时间戳>.json),误删可找回;仅清 GUI 登记簿,
/// agent 侧 ~/.qidi/sessions 的对话内容不受影响。
///
/// 返回实际被清空的会话 ID 列表(调用方据此清理桥内状态)与提示信息。
pub fn clear_sessions(dir: &Path, archive: bool) -> Result<(Vec<String>, String), std::io::Error> {
    let _lock = SessionsLock::acquire(dir)?;
    let path = dir.join("sessions.json");
    if !path.exists() {
        return Ok((Vec::new(), "没有历史会话".to_string()));
    }
    let list = load_sessions(dir)?;
    let cleared: Vec<String> = list.iter().map(|s| s.session_id.clone()).collect();
    if archive {
        // 毫秒级:同一秒内"存新会话→清空"会在 Windows rename 上撞名(k3 审计)
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let archived = dir.join(format!("sessions-archive-{stamp}.json"));
        std::fs::rename(&path, &archived)?;
        Ok((
            cleared,
            format!(
                "已清空历史会话,原登记簿归档为 {}",
                archived.file_name().unwrap_or_default().to_string_lossy()
            ),
        ))
    } else {
        std::fs::remove_file(&path)?;
        Ok((cleared, "已清空历史会话".to_string()))
    }
}

/// 设置会话标题(不存在则 NotFound)。公共写入口,锁内完成读改写。
pub fn set_title(dir: &Path, session_id: &str, title: &str) -> std::io::Result<()> {
    let session_id = session_id.to_string();
    let title = title.to_string();
    locked_read_modify_write(dir, |list| {
        match list.iter_mut().find(|s| s.session_id == session_id) {
            Some(s) => {
                s.title = Some(title);
                Ok(())
            }
            None => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "会话未登记",
            )),
        }
    })
}

/// 删除单条会话(T4b,审计 C15)。公共写入口,锁内完成读改写。
///
/// `archive=true` 时先把该条追加进 `<dir>/sessions-archive-<时间戳>.json`
/// (读现有数组→push→写回,不存在则新建;时间戳毫秒格式),再登记簿移除。
/// 返回被删除的记录(调用方据此清理桥内状态)。未登记则返回 NotFound。
pub fn delete_session_with_archive(
    dir: &Path,
    session_id: &str,
    archive: bool,
) -> std::io::Result<PersistedSession> {
    let _lock = SessionsLock::acquire(dir)?;
    let mut list = load_sessions(dir)?;
    let Some(pos) = list.iter().position(|s| s.session_id == session_id) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "会话未登记",
        ));
    };
    let removed = list.remove(pos);
    if archive {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let path = dir.join(format!("sessions-archive-{stamp}.json"));
        let mut archived_list = load_archive_for_append(&path);
        archived_list.push(removed.clone());
        let json = serde_json::to_string_pretty(&archived_list)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        std::fs::write(&path, json)?;
    }
    save_sessions_unlocked(dir, &list)?;
    Ok(removed)
}

/// 读取已有归档以便追加。归档损坏时**改名留证**再重建,而不是静默覆盖:
/// 直接 `unwrap_or_default()` 会把上一份归档(可能是唯一的删除留档)抹掉
/// (体检 P2)。改名目标按毫秒 + pid 唯一,失败只记日志、不阻断删除流程。
fn load_archive_for_append(path: &Path) -> Vec<PersistedSession> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(_) => return Vec::new(), // 不存在/不可读:从空归档开始
    };
    match serde_json::from_str::<Vec<PersistedSession>>(&raw) {
        Ok(list) => list,
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "会话归档损坏,改名留证后重建"
            );
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let evidence = parent.join(format!("{name}.corrupt-{stamp}-{}", std::process::id()));
            if let Err(rename_err) = std::fs::rename(path, &evidence) {
                tracing::warn!(
                    path = %path.display(),
                    error = %rename_err,
                    "归档损坏留证失败(继续以空归档写入)"
                );
            }
            Vec::new()
        }
    }
}

/// 便于测试:使用调用方给定的目录。
pub fn temp_dir_for_test() -> Option<PathBuf> {
    Some(std::env::temp_dir().join(format!("qidiwork-test-{}", std::process::id())))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn fresh_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("qidiwork-persist-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// 断言:无 `sessions.json.tmp.*` 临时文件残留(精确前缀匹配,不扫描无关文件)。
    fn assert_no_tmp_residue(dir: &Path) {
        let prefix = "sessions.json.tmp.";
        let mut residue: Vec<String> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with(prefix) {
                    residue.push(n);
                }
            }
        }
        assert!(residue.is_empty(), "临时文件残留: {residue:?}");
    }

    #[test]
    fn load_missing_is_empty() {
        let dir = fresh_dir("missing");
        assert!(load_sessions(&dir).unwrap().is_empty());
    }

    /// `sessions.json` 是目录(非 NotFound 的 IO 错误)必须原样上抛,
    /// 不得被误当空列表(审计 C15)。
    #[test]
    fn sessions_json_as_directory_returns_io_err() {
        let dir = fresh_dir("isdir");
        std::fs::create_dir_all(dir.join("sessions.json")).unwrap();
        let err = load_sessions(&dir).unwrap_err();
        assert!(
            err.kind() != std::io::ErrorKind::NotFound,
            "目录路径不是 NotFound,应原样上抛: {err:?}"
        );
    }

    #[test]
    fn upsert_and_roundtrip() {
        let dir = fresh_dir("upsert");
        upsert_session(
            &dir,
            PersistedSession {
                session_id: "a".into(),
                cwd: "C:\\ws".into(),
                title: None,
                task: None,
            },
        )
        .unwrap();
        upsert_session(
            &dir,
            PersistedSession {
                session_id: "a".into(),
                cwd: "C:\\ws2".into(),
                title: None,
                task: None,
            },
        )
        .unwrap();
        upsert_session(
            &dir,
            PersistedSession {
                session_id: "b".into(),
                cwd: "C:\\ws".into(),
                title: None,
                task: None,
            },
        )
        .unwrap();
        let list = load_sessions(&dir).unwrap();
        assert_eq!(list.len(), 2, "同 id 去重");
        assert!(
            list.iter()
                .any(|s| s.session_id == "a" && s.cwd == "C:\\ws2")
        );
        assert_no_tmp_residue(&dir);
    }

    #[test]
    fn corrupt_file_quarantined() {
        let dir = fresh_dir("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("sessions.json"), "not json").unwrap();
        // 损坏必须返回 Err(审计 C15:不再当空列表)
        let err = load_sessions(&dir).unwrap_err();
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::InvalidData,
            "损坏返回 InvalidData"
        );
        assert!(
            dir.read_dir().unwrap().filter_map(|e| e.ok()).any(|e| e
                .file_name()
                .to_string_lossy()
                .starts_with("sessions.json.corrupt")),
            "损坏文件应改名留证(带时间戳)"
        );
    }
    #[test]
    fn set_title_roundtrip() {
        let dir = fresh_dir("title");
        upsert_session(
            &dir,
            PersistedSession {
                session_id: "s1".into(),
                cwd: "C:\\ws".into(),
                title: None,
                task: None,
            },
        )
        .unwrap();
        set_title(&dir, "s1", "写标书任务").unwrap();
        let list = load_sessions(&dir).unwrap();
        assert_eq!(list[0].title.as_deref(), Some("写标书任务"));
        // 未登记会话报错
        assert!(set_title(&dir, "ghost", "x").is_err());
    }

    #[test]
    fn clear_sessions_archives_then_empties() {
        let dir = fresh_dir("clear");
        upsert_session(
            &dir,
            PersistedSession {
                session_id: "s1".into(),
                cwd: "C:\\ws".into(),
                title: None,
                task: None,
            },
        )
        .unwrap();
        let (cleared, msg) = clear_sessions(&dir, true).unwrap();
        assert_eq!(cleared, vec!["s1".to_string()], "返回实际清空的 ID");
        assert!(msg.contains("归档"));
        assert!(!dir.join("sessions.json").exists(), "登记簿已清空");
        let archived: Vec<_> = dir
            .read_dir()
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("sessions-archive-")
            })
            .collect();
        assert_eq!(archived.len(), 1, "归档文件存在");
        // 再清一次:没有可清的,提示但不报错,清空列表为空
        let (cleared2, msg2) = clear_sessions(&dir, false).unwrap();
        assert!(cleared2.is_empty(), "无可清会话时返回空列表");
        assert!(msg2.contains("没有历史会话"));
    }

    #[test]
    fn legacy_file_without_title_field_loads() {
        let dir = fresh_dir("legacy");
        std::fs::create_dir_all(&dir).unwrap();
        // 旧版字段集(无 title):serde default 必须可读
        std::fs::write(
            dir.join("sessions.json"),
            r#"[{"session_id":"old","cwd":"C:\\ws"}]"#,
        )
        .unwrap();
        let list = load_sessions(&dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, None);
    }

    /// 旧版 sessions.json(无 task 字段)必须能反序列化:serde default
    /// 保持向后兼容,读到的绑定为 None。
    #[test]
    fn legacy_file_without_task_field_loads() {
        let dir = fresh_dir("legacy-task");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("sessions.json"),
            r#"[{"session_id":"old","cwd":"C:\\ws","title":"周报"}]"#,
        )
        .unwrap();
        let list = load_sessions(&dir).unwrap();
        assert_eq!(list.len(), 1, "无 task 字段的旧 JSON 必须可读");
        assert_eq!(list[0].task, None, "缺省即未绑定");
        assert_eq!(list[0].title.as_deref(), Some("周报"));
    }

    /// 带绑定的会话落盘后原样读回(写侧支持 task 字段)。
    #[test]
    fn upsert_roundtrip_preserves_task_binding() {
        let dir = fresh_dir("task-roundtrip");
        upsert_session(
            &dir,
            PersistedSession {
                session_id: "s1".into(),
                cwd: "C:\\ws".into(),
                title: None,
                task: Some("写标书".into()),
            },
        )
        .unwrap();
        let list = load_sessions(&dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].task.as_deref(), Some("写标书"));
    }

    /// `delete_session_with_archive`:锁内归档 + 删除,返回被删记录;
    /// 未登记返回 NotFound;无残留临时文件。
    #[test]
    fn delete_with_archive_returns_record_and_removes() {
        let dir = fresh_dir("delete");
        upsert_session(
            &dir,
            PersistedSession {
                session_id: "s1".into(),
                cwd: "C:\\ws".into(),
                title: Some("标题".into()),
                task: None,
            },
        )
        .unwrap();
        let removed = delete_session_with_archive(&dir, "s1", true).unwrap();
        assert_eq!(removed.session_id, "s1");
        assert_eq!(removed.title.as_deref(), Some("标题"));
        assert!(load_sessions(&dir).unwrap().is_empty(), "登记簿已删除");
        let archived: Vec<_> = dir
            .read_dir()
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("sessions-archive-")
            })
            .collect();
        assert_eq!(archived.len(), 1, "归档文件存在");
        assert_no_tmp_residue(&dir);
        // 未登记返回 NotFound
        assert_eq!(
            delete_session_with_archive(&dir, "ghost", false)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
    }

    /// 归档损坏:追加前必须把损坏文件改名留证,不能用空数组静默覆盖
    /// (否则上一份删除留档凭空消失,体检 P2)。
    #[test]
    fn corrupt_archive_is_preserved_before_append() {
        let dir = fresh_dir("archive-corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("sessions-archive-123.json");
        std::fs::write(&archive, b"{not json").unwrap();

        let loaded = load_archive_for_append(&archive);
        assert!(loaded.is_empty(), "损坏归档按空归档继续");
        assert!(!archive.exists(), "损坏归档必须改名,不能原地覆盖");
        let evidence: Vec<_> = dir
            .read_dir()
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(evidence.len(), 1, "损坏留证文件应存在");
        assert_eq!(
            std::fs::read(evidence[0].path()).unwrap(),
            b"{not json",
            "留证内容必须是原始损坏内容"
        );
        // 正常归档按原数组追加
        let good = dir.join("sessions-archive-456.json");
        std::fs::write(&good, r#"[{"session_id":"keep","cwd":"C:\\ws"}]"#).unwrap();
        let list = load_archive_for_append(&good);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].session_id, "keep");
        assert!(good.exists(), "有效归档不得被改名");
    }

    /// 同进程并发写入(多线程)只验证 GUI 内锁(审计 C15 注):并发 upsert
    /// 去重后不丢会话、不产生残留临时文件。**不冒充跨进程证明**——跨进程
    /// 互斥由 fs2 排他锁保证,单进程线程测试无法证明进程间行为。
    #[test]
    fn concurrent_upserts_inside_process_are_serialized() {
        let dir = fresh_dir("concurrent");
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let d = dir.clone();
                std::thread::spawn(move || {
                    upsert_session(
                        &d,
                        PersistedSession {
                            session_id: format!("s{i}"),
                            cwd: "C:\\ws".into(),
                            title: None,
                            task: None,
                        },
                    )
                    .unwrap();
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let list = load_sessions(&dir).unwrap();
        assert_eq!(list.len(), 8, "8 条并发写入全部保留");
        assert_no_tmp_residue(&dir);
    }
}
