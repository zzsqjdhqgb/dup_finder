use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

/// 重复文件组数据结构
#[derive(Clone, Debug)]
pub struct DuplicateGroup {
    pub file_size: u64,
    pub hash: String,
    pub files: Vec<PathBuf>,
}

/// 扫描过程中用于主子线程通信的信令
pub enum ScanMessage {
    Progress(String),               // 当前扫描路径进度
    Count(usize),                   // 已发现的文件总数
    Completed(Vec<DuplicateGroup>), // 扫描完成传递的结果
    Failed(String),                 // 异常退出信息
}

/// 安全读取文件并转为 16 进制哈希（兼容所有 sha2 版本）
pub fn hash_file_safe(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = [0; 16384]; // 16KB 缓冲器
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => hasher.update(&buffer[..count]),
            Err(_) => return None,
        }
    }
    
    // 手动转为十六进制字符串，避免在 Hasher 结果上直接调 LowerHex 引发编译问题
    let result = hasher.finalize();
    let mut s = String::with_capacity(64);
    for byte in result.iter() {
        s.push_str(&format!("{:02x}", byte));
    }
    Some(s)
}

/// 格式化文件尺寸输出
pub fn format_size(size: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;

    if size >= GB {
        format!("{:.2} GB", size as f64 / GB as f64)
    } else if size >= MB {
        format!("{:.2} MB", size as f64 / MB as f64)
    } else if size >= KB {
        format!("{:.2} KB", size as f64 / KB as f64)
    } else {
        format!("{} B", size)
    }
}

/// 扫描引擎主逻辑（在后台独立线程上工作）
pub fn run_scanner(path: PathBuf, tx: Sender<ScanMessage>) {
    if !path.exists() || !path.is_dir() {
        let _ = tx.send(ScanMessage::Failed("错误：路径不存在或不是一个文件夹目录。".to_string()));
        return;
    }

    let mut files_by_size: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    let mut count = 0;

    for entry in WalkDir::new(&path).into_iter().filter_map(|e| e.ok()) {
        if tx.send(ScanMessage::Count(count)).is_err() {
            return; // 若主界面退出，提早关闭线程
        }

        if entry.file_type().is_file() {
            if let Ok(metadata) = entry.metadata() {
                let size = metadata.len();
                if size > 0 { // 过滤 0 字节文件
                    files_by_size.entry(size).or_default().push(entry.into_path());
                    count += 1;
                }
            }
        }
    }

    // 第一阶段：提取大小重复的组
    let potential_duplicates: Vec<(u64, Vec<PathBuf>)> = files_by_size
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .collect();

    let mut groups = Vec::new();

    // 第二阶段：在可能重复的组内执行精确的 SHA256 指纹比对
    for (size, paths) in potential_duplicates {
        let mut by_hash: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for path in paths {
            if tx.send(ScanMessage::Progress(path.to_string_lossy().into_owned())).is_err() {
                return;
            }

            if let Some(hash) = hash_file_safe(&path) {
                by_hash.entry(hash).or_default().push(path);
            }
        }

        for (hash, paths) in by_hash {
            if paths.len() > 1 {
                groups.push(DuplicateGroup {
                    file_size: size,
                    hash,
                    files: paths,
                });
            }
        }
    }

    // 按大小降序
    groups.sort_by(|a, b| b.file_size.cmp(&a.file_size));

    let _ = tx.send(ScanMessage::Completed(groups));
}