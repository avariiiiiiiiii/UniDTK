//! Pure state, natural sorting, path math, and formatting for the native Explorer overlay.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::Value;

pub const MY_PC: &str = "::MY_PC::";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileItem {
    pub name: String,
    pub path: String,
    pub ext: String,
    pub is_dir: bool,
    pub is_hidden: bool,
    pub file_size: Option<u64>,
    pub modified_time: Option<String>,
    pub created_time: Option<String>,
    pub modified_raw: i64,
    pub created_raw: i64,
}

impl FileItem {
    pub fn from_json(v: &Value) -> Option<Self> {
        let name = v.get("name")?.as_str()?.to_string();
        let path = v.get("path")?.as_str()?.to_string();
        let is_dir = v.get("is_dir").and_then(Value::as_bool).unwrap_or(false);
        let ext = if is_dir {
            String::new()
        } else {
            Path::new(&name)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default()
        };
        Some(Self {
            name,
            path,
            ext,
            is_dir,
            is_hidden: v.get("is_hidden").and_then(Value::as_bool).unwrap_or(false),
            file_size: v.get("file_size").and_then(Value::as_u64),
            modified_time: v.get("modified_time").and_then(Value::as_str).map(String::from),
            created_time: v.get("created_time").and_then(Value::as_str).map(String::from),
            modified_raw: v.get("modified_time_raw").and_then(Value::as_i64).unwrap_or(0),
            created_raw: v.get("created_time_raw").and_then(Value::as_i64).unwrap_or(0),
        })
    }

    pub fn is_image(&self) -> bool {
        !self.is_dir && is_image_ext(&self.ext)
    }

    pub fn is_text(&self) -> bool {
        !self.is_dir && is_text_ext(&self.ext)
    }

    pub fn is_zip(&self) -> bool {
        !self.is_dir && self.ext == "zip"
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriveInfo {
    pub display: String,
    pub path: String,
    pub is_removable: bool,
    pub total_space: Option<u64>,
    pub free_space: Option<u64>,
}

impl DriveInfo {
    pub fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            display: v.get("display")?.as_str()?.to_string(),
            path: v.get("path")?.as_str()?.to_string(),
            is_removable: v.get("is_removable").and_then(Value::as_bool).unwrap_or(false),
            total_space: v.get("total_space").and_then(Value::as_u64),
            free_space: v.get("free_space").and_then(Value::as_u64),
        })
    }

    pub fn used_fraction(&self) -> Option<f32> {
        let total = self.total_space.filter(|t| *t > 0)?;
        let free = self.free_space?;
        let used = total.saturating_sub(free);
        Some((used as f64 / total as f64).clamp(0.0, 1.0) as f32)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserPlace {
    pub name: String,
    pub path: String,
    pub kind: String,
}

impl UserPlace {
    pub fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            name: v.get("name")?.as_str()?.to_string(),
            path: v.get("path")?.as_str()?.to_string(),
            kind: v.get("kind").and_then(Value::as_str).unwrap_or("folder").to_string(),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    pub ext: String,
    pub score: f32,
}

impl SearchHit {
    pub fn from_json(v: &Value) -> Option<Self> {
        let name = v.get("name")?.as_str()?.to_string();
        let path = v.get("path")?.as_str()?.to_string();
        let is_dir = v.get("is_dir").and_then(Value::as_bool).unwrap_or(false);
        let ext = if is_dir {
            String::new()
        } else {
            Path::new(&name)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default()
        };
        Some(Self {
            path,
            name,
            is_dir,
            ext,
            score: v.get("score").and_then(Value::as_f64).unwrap_or(0.0) as f32,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SortColumn {
    Name,
    Modified,
    Type,
    Size,
}

impl SortColumn {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Modified => "modified",
            Self::Type => "type",
            Self::Size => "size",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "modified" => Self::Modified,
            "type" => Self::Type,
            "size" => Self::Size,
            _ => Self::Name,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ViewMode {
    List,
    Grid,
}

#[derive(Clone, Debug)]
pub struct Tab {
    pub id: u64,
    pub path: String,
    pub title: String,
    pub history: Vec<String>,
    pub history_index: usize,
    pub items: Vec<FileItem>,
    pub loading: bool,
    pub error: Option<String>,
    pub nav_gen: u64,
    pub scroll_y: f32,
}

impl Tab {
    pub fn new(id: u64, path: String) -> Self {
        let path = if path.is_empty() { MY_PC.to_string() } else { path };
        let title = tab_title(&path);
        Self {
            id,
            title,
            history: vec![path.clone()],
            history_index: 0,
            path,
            items: Vec::new(),
            loading: false,
            error: None,
            nav_gen: 0,
            scroll_y: 0.0,
        }
    }

    pub fn can_back(&self) -> bool {
        self.history_index > 0
    }

    pub fn can_forward(&self) -> bool {
        self.history_index + 1 < self.history.len()
    }

    pub fn can_up(&self) -> bool {
        self.path != MY_PC
    }
}

#[derive(Clone, Debug, Default)]
pub struct ClipboardState {
    pub paths: Vec<String>,
    pub cut: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThumbState {
    Pending,
    Ready(String),
    Failed,
}

#[derive(Clone, Debug)]
pub struct ContextMenu {
    pub x: f32,
    pub y: f32,
    pub target_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CtxAction {
    Open,
    OpenTerminal,
    NewFolder,
    NewFile,
    Rename,
    Copy,
    Cut,
    Paste,
    CopyPath,
    CompressZip,
    ExtractZip,
    Delete,
    Refresh,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerMode {
    pub id: u64,
    pub folder: bool,
    pub title: String,
}

#[derive(Clone, Debug)]
pub struct PreviewData {
    pub path: String,
    pub text: Option<String>,
    pub text_loading: bool,
    pub md5: Option<String>,
    pub md5_loading: bool,
    pub sha256: Option<String>,
    pub sha256_loading: bool,
}

impl PreviewData {
    pub fn for_path(path: String) -> Self {
        Self {
            path,
            text: None,
            text_loading: false,
            md5: None,
            md5_loading: false,
            sha256: None,
            sha256_loading: false,
        }
    }
}

pub struct Model {
    pub revision: u64,
    pub tabs: Vec<Tab>,
    pub active_tab: usize,
    pub next_tab_id: u64,
    pub tabs_restored: bool,
    pub places: Vec<UserPlace>,
    pub drives: Vec<DriveInfo>,
    pub drives_loaded: bool,
    pub sort_col: SortColumn,
    pub sort_asc: bool,
    pub view_mode: ViewMode,
    pub show_preview: bool,
    pub selected: HashSet<String>,
    pub focus_path: Option<String>,
    pub anchor_path: Option<String>,
    pub clipboard: ClipboardState,
    pub thumbs: HashMap<String, ThumbState>,
    pub thumbs_in_flight: usize,
    pub preview: Option<PreviewData>,
    pub context_menu: Option<ContextMenu>,
    /// Snapshot drawn while the context menu folds back into its point/row.
    pub context_menu_closing: Option<ContextMenu>,
    pub renaming_path: Option<String>,
    pub editing_address: bool,
    pub search_query: String,
    pub search_active: bool,
    pub search_loading: bool,
    pub search_indexed_root: Option<String>,
    pub search_results: Vec<SearchHit>,
    pub search_seq: u64,
    pub busy_label: Option<String>,
    pub last_click: Option<(String, std::time::Instant)>,
    pub picker: Option<PickerMode>,
    pub pending_reveal_file: Option<String>,
}

impl Default for Model {
    fn default() -> Self {
        Self {
            revision: 1,
            tabs: vec![Tab::new(1, MY_PC.to_string())],
            active_tab: 0,
            next_tab_id: 2,
            tabs_restored: false,
            places: Vec::new(),
            drives: Vec::new(),
            drives_loaded: false,
            sort_col: SortColumn::Name,
            sort_asc: true,
            view_mode: ViewMode::Grid,
            show_preview: false,
            selected: HashSet::new(),
            focus_path: None,
            anchor_path: None,
            clipboard: ClipboardState::default(),
            thumbs: HashMap::new(),
            thumbs_in_flight: 0,
            preview: None,
            context_menu: None,
            context_menu_closing: None,
            renaming_path: None,
            editing_address: false,
            search_query: String::new(),
            search_active: false,
            search_loading: false,
            search_indexed_root: None,
            search_results: Vec::new(),
            search_seq: 0,
            busy_label: None,
            last_click: None,
            picker: None,
            pending_reveal_file: None,
        }
    }
}

impl Model {
    pub fn bump(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn tab(&self) -> &Tab {
        &self.tabs[self.active_tab.min(self.tabs.len().saturating_sub(1))]
    }

    pub fn tab_mut(&mut self) -> &mut Tab {
        let idx = self.active_tab.min(self.tabs.len().saturating_sub(1));
        &mut self.tabs[idx]
    }

    pub fn resort_active(&mut self) {
        let col = self.sort_col;
        let asc = self.sort_asc;
        sort_items(&mut self.tab_mut().items, col, asc);
        self.bump();
    }

    pub fn selected_items(&self) -> Vec<&FileItem> {
        self.tab()
            .items
            .iter()
            .filter(|item| self.selected.contains(&item.path))
            .collect()
    }

    pub fn selected_total_bytes(&self) -> u64 {
        self.selected_items()
            .iter()
            .filter_map(|i| i.file_size)
            .sum()
    }

    /// Resolves the currently pickable file or folder path when `picker` mode is active.
    pub fn picker_candidate(&self) -> Option<String> {
        let picker = self.picker.as_ref()?;
        let tab = self.tab();
        let single_selected = self
            .focus_path
            .as_deref()
            .filter(|p| self.selected.contains(*p))
            .or_else(|| {
                (self.selected.len() == 1)
                    .then(|| self.selected.iter().next().map(String::as_str))
                    .flatten()
            });
        if picker.folder {
            if let Some(sel) = single_selected {
                if tab.items.iter().any(|i| i.path == sel && i.is_dir) {
                    return Some(sel.to_string());
                }
            }
            if tab.path != MY_PC {
                return Some(tab.path.clone());
            }
            None
        } else {
            let sel = single_selected?;
            if self.search_active {
                return self
                    .search_results
                    .iter()
                    .find(|h| h.path == sel && !h.is_dir)
                    .map(|h| h.path.clone());
            }
            tab.items
                .iter()
                .find(|i| i.path == sel && !i.is_dir)
                .map(|i| i.path.clone())
        }
    }
}

pub fn is_image_ext(ext: &str) -> bool {
    matches!(ext, "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico")
}

pub fn is_text_ext(ext: &str) -> bool {
    matches!(
        ext,
        "txt" | "md" | "log" | "csv" | "json" | "xml" | "yaml" | "yml" | "toml" | "ini" | "cfg"
            | "conf" | "rs" | "py" | "js" | "ts" | "jsx" | "tsx" | "c" | "cpp" | "h" | "hpp"
            | "go" | "java" | "cs" | "html" | "css" | "sh" | "ps1" | "bat" | "cmd" | "sql"
    )
}

pub fn normalize_input_path(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case(MY_PC)
        || trimmed.eq_ignore_ascii_case("this pc")
        || trimmed == "Этот компьютер"
    {
        return MY_PC.to_string();
    }
    if trimmed.len() == 1 && trimmed.as_bytes()[0].is_ascii_alphabetic() {
        return format!("{}:\\", (trimmed.as_bytes()[0] as char).to_ascii_uppercase());
    }
    if trimmed.len() == 2 && trimmed.ends_with(':') && trimmed.as_bytes()[0].is_ascii_alphabetic() {
        return format!("{}:\\", (trimmed.as_bytes()[0] as char).to_ascii_uppercase());
    }
    let mut normalized = trimmed.replace('/', "\\");
    if normalized.len() == 3
        && normalized.as_bytes()[0].is_ascii_alphabetic()
        && normalized.as_bytes()[1] == b':'
        && normalized.as_bytes()[2] == b'\\'
    {
        let drive = (normalized.as_bytes()[0] as char).to_ascii_uppercase();
        return format!("{drive}:\\");
    }
    while normalized.len() > 3 && normalized.ends_with('\\') {
        normalized.pop();
    }
    normalized
}

pub fn parent_path(path: &str) -> String {
    if path == MY_PC || path.is_empty() {
        return MY_PC.to_string();
    }
    let clean = normalize_input_path(path);
    if clean.len() <= 3 && clean.ends_with(":\\") {
        return MY_PC.to_string();
    }
    match Path::new(&clean).parent() {
        Some(p) if !p.as_os_str().is_empty() => normalize_input_path(&p.to_string_lossy()),
        _ => MY_PC.to_string(),
    }
}

pub fn tab_title(path: &str) -> String {
    if path == MY_PC || path.is_empty() {
        return "Этот компьютер".to_string();
    }
    let clean = normalize_input_path(path);
    if clean.len() == 3 && clean.ends_with(":\\") {
        return format!("Диск ({})", &clean[..2]);
    }
    Path::new(&clean)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or(clean)
}

/// Breaks a path into clickable `(label, full_path)` breadcrumb segments.
pub fn breadcrumbs(path: &str) -> Vec<(String, String)> {
    let mut out = vec![("Этот компьютер".to_string(), MY_PC.to_string())];
    if path == MY_PC || path.is_empty() {
        return out;
    }
    let clean = normalize_input_path(path);
    let mut parts = clean.split('\\').filter(|s| !s.is_empty());
    let Some(first) = parts.next() else {
        return out;
    };
    let mut acc = if first.ends_with(':') {
        format!("{first}\\")
    } else if clean.starts_with("\\\\") {
        format!("\\\\{first}")
    } else {
        first.to_string()
    };
    out.push((first.to_string(), acc.clone()));
    for part in parts {
        if !acc.ends_with('\\') {
            acc.push('\\');
        }
        acc.push_str(part);
        out.push((part.to_string(), acc.clone()));
    }
    out
}

/// Natural numeric + case-insensitive string comparison (`file2` < `file10`).
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut ia = a.chars().peekable();
    let mut ib = b.chars().peekable();
    loop {
        match (ia.peek(), ib.peek()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(&ca), Some(&cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(&c) = ia.peek() {
                    if c.is_ascii_digit() {
                        na.push(c);
                        ia.next();
                    } else {
                        break;
                    }
                }
                let mut nb = String::new();
                while let Some(&c) = ib.peek() {
                    if c.is_ascii_digit() {
                        nb.push(c);
                        ib.next();
                    } else {
                        break;
                    }
                }
                let sa = na.trim_start_matches('0');
                let sb = nb.trim_start_matches('0');
                let ord = sa.len().cmp(&sb.len()).then_with(|| sa.cmp(sb));
                if ord != Ordering::Equal {
                    return ord;
                }
                let len_ord = na.len().cmp(&nb.len());
                if len_ord != Ordering::Equal {
                    return len_ord;
                }
            }
            (Some(&ca), Some(&cb)) => {
                ia.next();
                ib.next();
                let ord = ca.to_lowercase().cmp(cb.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

pub fn sort_items(items: &mut [FileItem], col: SortColumn, asc: bool) {
    items.sort_by(|a, b| {
        // Folders always precede files.
        match (a.is_dir, b.is_dir) {
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            _ => {}
        }
        let primary = match col {
            SortColumn::Name => natural_cmp(&a.name, &b.name),
            SortColumn::Modified => a.modified_raw.cmp(&b.modified_raw),
            SortColumn::Type => a.ext.cmp(&b.ext),
            SortColumn::Size => a.file_size.unwrap_or(0).cmp(&b.file_size.unwrap_or(0)),
        };
        let ordered = if asc { primary } else { primary.reverse() };
        ordered.then_with(|| natural_cmp(&a.name, &b.name))
    });
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let b = bytes as f64;
    if b >= TB {
        format!("{:.2} ТБ", b / TB)
    } else if b >= GB {
        format!("{:.1} ГБ", b / GB)
    } else if b >= MB {
        format!("{:.1} МБ", b / MB)
    } else if b >= KB {
        format!("{:.0} КБ", b / KB)
    } else {
        format!("{bytes} Б")
    }
}

pub fn join_child(dir: &str, name: &str) -> String {
    let base = normalize_input_path(dir);
    if base.ends_with('\\') {
        format!("{base}{name}")
    } else {
        format!("{base}\\{name}")
    }
}

pub fn unique_copy_name(dir_items: &[FileItem], base_name: &str, is_dir: bool) -> String {
    let existing: HashSet<String> = dir_items.iter().map(|i| i.name.to_lowercase()).collect();
    if !existing.contains(&base_name.to_lowercase()) {
        return base_name.to_string();
    }
    let (stem, ext) = if is_dir {
        (base_name, "")
    } else if let Some(dot) = base_name.rfind('.') {
        if dot > 0 {
            (&base_name[..dot], &base_name[dot..])
        } else {
            (base_name, "")
        }
    } else {
        (base_name, "")
    };
    let first = format!("{stem} — копия{ext}");
    if !existing.contains(&first.to_lowercase()) {
        return first;
    }
    for n in 2..10_000 {
        let cand = format!("{stem} — копия ({n}){ext}");
        if !existing.contains(&cand.to_lowercase()) {
            return cand;
        }
    }
    format!("{stem} — копия{ext}")
}

pub fn next_free_name(dir_items: &[FileItem], base: &str, ext: &str) -> String {
    let existing: HashSet<String> = dir_items.iter().map(|i| i.name.to_lowercase()).collect();
    let first = format!("{base}{ext}");
    if !existing.contains(&first.to_lowercase()) {
        return first;
    }
    for n in 2..10_000 {
        let cand = format!("{base} ({n}){ext}");
        if !existing.contains(&cand.to_lowercase()) {
            return cand;
        }
    }
    first
}

pub fn plural_items(n: usize) -> String {
    let m10 = n % 10;
    let m100 = n % 100;
    let word = if m10 == 1 && m100 != 11 {
        "элемент"
    } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
        "элемента"
    } else {
        "элементов"
    };
    format!("{n} {word}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(name: &str, is_dir: bool, size: Option<u64>, mtime: i64) -> FileItem {
        let ext = if is_dir {
            String::new()
        } else {
            Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase()
        };
        FileItem {
            name: name.to_string(),
            path: format!("C:\\test\\{name}"),
            ext,
            is_dir,
            is_hidden: false,
            file_size: size,
            modified_time: None,
            created_time: None,
            modified_raw: mtime,
            created_raw: mtime,
        }
    }

    #[test]
    fn natural_sorting_places_folders_first_and_orders_numbers() {
        let mut items = vec![
            mk("file10.txt", false, Some(10), 1),
            mk("file2.txt", false, Some(2), 2),
            mk("beta", true, None, 3),
            mk("Alpha", true, None, 4),
            mk("file1.txt", false, Some(1), 5),
        ];
        sort_items(&mut items, SortColumn::Name, true);
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "beta", "file1.txt", "file2.txt", "file10.txt"]);

        sort_items(&mut items, SortColumn::Size, false);
        let names_desc: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names_desc, vec!["Alpha", "beta", "file10.txt", "file2.txt", "file1.txt"]);
    }

    #[test]
    fn sorting_10000_entries_stays_fast() {
        let mut items: Vec<FileItem> = (0..10_000)
            .map(|i| mk(&format!("photo_{}.png", 10_000 - i), i % 50 == 0, Some(i as u64 * 1024), i as i64))
            .collect();
        let t0 = std::time::Instant::now();
        sort_items(&mut items, SortColumn::Name, true);
        assert_eq!(items.len(), 10_000);
        assert!(items[0].is_dir);
        assert!(t0.elapsed().as_millis() < 250, "sorting 10k entries took {:?}", t0.elapsed());
    }

    #[test]
    fn breadcrumbs_and_parent_navigation_handle_drives_and_my_pc() {
        assert_eq!(normalize_input_path("c:"), "C:\\");
        assert_eq!(parent_path("C:\\Users\\admin"), "C:\\Users");
        assert_eq!(parent_path("C:\\Users"), "C:\\");
        assert_eq!(parent_path("C:\\"), MY_PC);
        assert_eq!(parent_path(MY_PC), MY_PC);

        let crumbs = breadcrumbs("C:\\Users\\admin\\Docs");
        let labels: Vec<&str> = crumbs.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(labels, vec!["Этот компьютер", "C:", "Users", "admin", "Docs"]);
        assert_eq!(crumbs[1].1, "C:\\");
        assert_eq!(crumbs[3].1, "C:\\Users\\admin");
    }

    #[test]
    fn unique_copy_and_new_folder_names_advance_cleanly() {
        let existing = vec![
            mk("Новая папка", true, None, 0),
            mk("Новая папка (2)", true, None, 0),
            mk("notes.txt", false, Some(5), 0),
            mk("notes — копия.txt", false, Some(5), 0),
        ];
        assert_eq!(next_free_name(&existing, "Новая папка", ""), "Новая папка (3)");
        assert_eq!(unique_copy_name(&existing, "notes.txt", false), "notes — копия (2).txt");
    }
}
