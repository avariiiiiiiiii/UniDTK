//! Icons for the native Explorer UI, tinted via theme ink tokens.
//!
//! File-type and folder SVGs live in `icons/file-types/` and `icons/folders/` and
//! mirror the old WebView icon set (`file-icons.js`): every icon uses
//! `currentColor` so the shell's `View::svg` tints it per theme.

pub const PC: &str = r#"<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="2" y="3" width="20" height="14" rx="2"/><line x1="8" y1="21" x2="16" y2="21"/><line x1="12" y1="17" x2="12" y2="21"/></svg>"#;
pub const DRIVE: &str = r#"<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="2" y="6" width="20" height="12" rx="2"/><line x1="6" y1="12" x2="6.01" y2="12"/><line x1="10" y1="12" x2="10.01" y2="12"/></svg>"#;
pub const ARROW_LEFT: &str = r#"<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="15 18 9 12 15 6"/></svg>"#;
pub const ARROW_RIGHT: &str = r#"<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="9 18 15 12 9 6"/></svg>"#;
pub const ARROW_UP: &str = r#"<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="18 15 12 9 6 15"/></svg>"#;
pub const REFRESH: &str = r#"<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="23 4 23 10 17 10"/><path d="M20.49 15a9 9 0 1 1-2.12-9.36L23 10"/></svg>"#;
pub const SEARCH: &str = r#"<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="11" cy="11" r="8"/><line x1="21" y1="21" x2="16.65" y2="16.65"/></svg>"#;
pub const LIST_VIEW: &str = r#"<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="8" y1="6" x2="21" y2="6"/><line x1="8" y1="12" x2="21" y2="12"/><line x1="8" y1="18" x2="21" y2="18"/><line x1="3" y1="6" x2="3.01" y2="6"/><line x1="3" y1="12" x2="3.01" y2="12"/><line x1="3" y1="18" x2="3.01" y2="18"/></svg>"#;
pub const GRID_VIEW: &str = r#"<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="3" width="7" height="7"/><rect x="14" y="3" width="7" height="7"/><rect x="14" y="14" width="7" height="7"/><rect x="3" y="14" width="7" height="7"/></svg>"#;
pub const PREVIEW: &str = r#"<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="3" width="18" height="18" rx="2"/><line x1="15" y1="3" x2="15" y2="21"/></svg>"#;
pub const PLUS: &str = r#"<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="12" y1="5" x2="12" y2="19"/><line x1="5" y1="12" x2="19" y2="12"/></svg>"#;
pub const CLOSE: &str = r#"<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>"#;
pub const NEW_FOLDER: &str = r#"<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/><line x1="12" y1="11" x2="12" y2="17"/><line x1="9" y1="14" x2="15" y2="14"/></svg>"#;
pub const TERMINAL: &str = r#"<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="4 17 10 11 4 5"/><line x1="12" y1="19" x2="20" y2="19"/></svg>"#;

pub fn icon_for_item(is_dir: bool, name: &str, path: &str) -> &'static str {
    if is_dir {
        folder_icon_for(name, path)
    } else {
        file_icon_for(name)
    }
}

/// File icon from a name: dotfiles and special names first, then extension,
/// matching the old WebView `getFileIconName` table.
pub fn file_icon_for(name: &str) -> &'static str {
    let lower = name.to_lowercase();
    let n = lower.trim();
    if n.is_empty() {
        return include_str!("icons/file-types/file-generic.svg");
    }

    if n.starts_with(".env") {
        return include_str!("icons/file-types/dot-env.svg");
    }
    match n {
        ".gitignore" | ".gitattributes" | ".gitmodules" | ".gitkeep" | ".gitconfig" => {
            return include_str!("icons/file-types/dot-git.svg");
        }
        ".editorconfig" => return include_str!("icons/file-types/dot-editorconfig.svg"),
        ".npmrc" | ".npmignore" | ".yarnrc" | ".yarnrc.yml" | ".pnpmfile.cjs" => {
            return include_str!("icons/file-types/dot-npm.svg");
        }
        "dockerfile" => return include_str!("icons/file-types/dot-docker.svg"),
        "tauri.conf.json" => return include_str!("icons/file-types/dot-tauri.svg"),
        "claude.json" => return include_str!("icons/file-types/dot-claude.svg"),
        "cargo.lock" | "cargo.toml" => return include_str!("icons/file-types/dot-cargo.svg"),
        "cookies.txt" => return include_str!("icons/file-types/dot-cookie.svg"),
        "archive.txt" => return include_str!("icons/file-types/dot-archive.svg"),
        "credentials.json" | "server_pass" => return include_str!("icons/file-types/dot-secret.svg"),
        _ => {}
    }
    if n.starts_with(".prettier") {
        return include_str!("icons/file-types/dot-prettier.svg");
    }
    if n.starts_with(".eslint") {
        return include_str!("icons/file-types/dot-eslint.svg");
    }
    if n.starts_with(".babel") {
        return include_str!("icons/file-types/dot-babel.svg");
    }
    if n.starts_with(".bash") {
        return include_str!("icons/file-types/dot-bash.svg");
    }
    if n.starts_with(".zsh") {
        return include_str!("icons/file-types/dot-zsh.svg");
    }
    if n.starts_with(".docker") {
        return include_str!("icons/file-types/dot-docker.svg");
    }
    if n.starts_with(".tauri") {
        return include_str!("icons/file-types/dot-tauri.svg");
    }
    if n.starts_with(".claude") {
        return include_str!("icons/file-types/dot-claude.svg");
    }
    if n.starts_with(".cargo") {
        return include_str!("icons/file-types/dot-cargo.svg");
    }
    if n.starts_with(".cookie") {
        return include_str!("icons/file-types/dot-cookie.svg");
    }
    if n.starts_with(".archive") {
        return include_str!("icons/file-types/dot-archive.svg");
    }
    if n.starts_with(".secret") {
        return include_str!("icons/file-types/dot-secret.svg");
    }
    if n.starts_with(".cleanup") {
        return include_str!("icons/file-types/dot-cleanup.svg");
    }
    if n.starts_with(".ai") {
        return include_str!("icons/file-types/dot-ai.svg");
    }

    let ext = n.rsplit('.').next().unwrap_or("");
    match ext {
        "js" | "mjs" | "cjs" | "jsx" => include_str!("icons/file-types/js.svg"),
        "ts" | "tsx" | "mts" | "cts" => include_str!("icons/file-types/ts.svg"),
        "html" | "htm" | "vue" | "svelte" | "astro" => include_str!("icons/file-types/html.svg"),
        "css" | "scss" | "less" | "sass" | "styl" => include_str!("icons/file-types/css.svg"),
        "json" | "jsonc" | "json5" => include_str!("icons/file-types/json.svg"),
        "xml" | "xsl" | "xslt" | "plist" => include_str!("icons/file-types/xml.svg"),
        "yaml" | "yml" | "toml" => include_str!("icons/file-types/yaml.svg"),
        "py" | "pyw" => include_str!("icons/file-types/py.svg"),
        "rs" => include_str!("icons/file-types/rs.svg"),
        "go" => include_str!("icons/file-types/go.svg"),
        "cs" | "csx" | "csproj" | "sln" => include_str!("icons/file-types/cs.svg"),
        "c" | "cc" | "cpp" | "cxx" | "h" | "hh" | "hpp" | "hxx" | "java" | "kt" | "kts"
        | "swift" | "dart" | "lua" | "rb" | "php" | "pl" | "r" | "gradle" | "cmake" | "wasm" => {
            include_str!("icons/file-types/code.svg")
        }
        "sh" | "bash" => include_str!("icons/file-types/dot-bash.svg"),
        "zsh" => include_str!("icons/file-types/dot-zsh.svg"),
        "bat" | "cmd" | "ps1" => include_str!("icons/file-types/txt.svg"),
        "sql" | "db" | "sqlite" | "sqlite3" => include_str!("icons/file-types/json.svg"),
        "md" | "mdx" | "markdown" => include_str!("icons/file-types/md.svg"),
        "pdf" => include_str!("icons/file-types/pdf.svg"),
        "doc" | "docx" | "odt" | "rtf" => include_str!("icons/file-types/doc.svg"),
        "xls" | "xlsx" | "csv" | "tsv" => include_str!("icons/file-types/xls.svg"),
        "ppt" | "pptx" | "odp" => include_str!("icons/file-types/ppt.svg"),
        "txt" | "log" | "ini" | "cfg" | "conf" | "properties" | "lock" | "ttf" | "otf"
        | "woff" | "woff2" => include_str!("icons/file-types/txt.svg"),
        "mp3" | "wav" | "flac" | "ogg" | "aac" | "m4a" | "wma" | "opus" => {
            include_str!("icons/file-types/mp3.svg")
        }
        "mp4" | "avi" | "mkv" | "mov" | "webm" | "flv" | "wmv" | "m4v" => {
            include_str!("icons/file-types/mp4.svg")
        }
        "jpg" | "jpeg" | "webp" | "avif" | "tiff" | "psd" => {
            include_str!("icons/file-types/jpg.svg")
        }
        "png" | "bmp" | "ico" => include_str!("icons/file-types/png.svg"),
        "svg" => include_str!("icons/file-types/svg.svg"),
        "gif" | "apng" => include_str!("icons/file-types/gif.svg"),
        "zip" | "tar" | "gz" | "bz2" | "xz" | "tgz" | "zst" | "iso" => {
            include_str!("icons/file-types/zip.svg")
        }
        "rar" | "7z" => include_str!("icons/file-types/rar.svg"),
        "exe" | "msi" | "dll" | "sys" | "com" | "apk" => {
            include_str!("icons/file-types/exe.svg")
        }
        _ => include_str!("icons/file-types/file-generic.svg"),
    }
}

/// Folder icon from its name and path, matching the old WebView
/// `getFolderIconName` table.
pub fn folder_icon_for(name: &str, path: &str) -> &'static str {
    let lower = name.to_lowercase();
    let n = lower.trim();
    let raw_path = path.to_lowercase().replace('\\', "/");

    if n == "desktop" || n == "рабочий стол" || raw_path.ends_with("/desktop") {
        return include_str!("icons/folders/folder-desktop.svg");
    }
    if n == "downloads" || n == "загрузки" || raw_path.ends_with("/downloads") {
        return include_str!("icons/folders/folder-downloads.svg");
    }
    if n == "documents" || n == "документы" || n == "my documents" || raw_path.ends_with("/documents") {
        return include_str!("icons/folders/folder-documents.svg");
    }
    if matches!(
        n,
        "pictures" | "photos" | "images" | "изображения" | "картинки" | "фото" | "фотографии"
    ) || raw_path.ends_with("/pictures")
        || raw_path.ends_with("/photos")
    {
        return include_str!("icons/folders/folder-pictures.svg");
    }
    if matches!(n, "music" | "audio" | "музыка" | "аудио") || raw_path.ends_with("/music") {
        return include_str!("icons/folders/folder-music.svg");
    }
    if matches!(n, "videos" | "movies" | "видео" | "фильмы")
        || raw_path.ends_with("/videos")
        || raw_path.ends_with("/movies")
    {
        return include_str!("icons/folders/folder-videos.svg");
    }
    if matches!(n, "recycle bin" | "корзина")
        || raw_path.contains("$recycle.bin")
    {
        return include_str!("icons/folders/folder-recycle.svg");
    }

    if n == ".minecraft" || n == "minecraft" || raw_path.contains(".minecraft") {
        return include_str!("icons/folders/folder-minecraft.svg");
    }
    if n == ".tlauncher" || n == "tlauncher" {
        return include_str!("icons/folders/folder-tlauncher.svg");
    }
    if n == ".obsidian" || n == "obsidian" || raw_path.contains(".obsidian") {
        return include_str!("icons/folders/folder-obsidian.svg");
    }
    if n.starts_with(".stfolder") || n.starts_with(".syncthing") || n == "syncthing" {
        return include_str!("icons/folders/folder-syncthing.svg");
    }
    if n == ".gallery" || n == "gallery" {
        return include_str!("icons/folders/folder-gallery.svg");
    }
    if n == "onedrive" || raw_path.contains("/onedrive") {
        return include_str!("icons/folders/folder-onedrive.svg");
    }
    if matches!(n, "saved games" | "сохраненные игры" | "games" | "игры") {
        return include_str!("icons/folders/folder-games.svg");
    }
    if matches!(n, "searches" | "поиски") {
        return include_str!("icons/folders/folder-searches.svg");
    }
    if matches!(n, "contacts" | "контакты") {
        return include_str!("icons/folders/folder-contacts.svg");
    }
    if matches!(n, "favorites" | "избранное") {
        return include_str!("icons/folders/folder-favorites.svg");
    }
    if matches!(n, "links" | "ссылки") {
        return include_str!("icons/folders/folder-links.svg");
    }
    if matches!(n, "mcps" | ".mcps") {
        return include_str!("icons/folders/folder-mcps.svg");
    }
    if matches!(n, "appdata" | ".appdata") || raw_path.contains("/appdata") {
        return include_str!("icons/folders/folder-appdata.svg");
    }
    if n == "_apphome" || n == "_devhome" || n == "devhome" {
        return include_str!("icons/folders/folder-devhome.svg");
    }
    if n == "_profile_config" || n == "profile_config" {
        return include_str!("icons/folders/folder-profile.svg");
    }
    if n.starts_with(".sandbox") || n.starts_with("sandbox") {
        return include_str!("icons/folders/folder-sandbox.svg");
    }
    if matches!(n, ".secret" | ".secrets" | "secrets" | "секреты") {
        return include_str!("icons/folders/folder-secret.svg");
    }
    if matches!(n, ".tmp" | "temp" | "tmp") {
        return include_str!("icons/folders/folder-temp.svg");
    }
    if matches!(n, ".thumbnails" | "thumbnails") {
        return include_str!("icons/folders/folder-thumbnails.svg");
    }
    if matches!(n, ".trash" | "trash") {
        return include_str!("icons/folders/folder-trash.svg");
    }
    if matches!(n, ".dotnet" | "dotnet") {
        return include_str!("icons/folders/folder-dotnet.svg");
    }
    if matches!(n, ".cache" | "cache") {
        return include_str!("icons/folders/folder-cache.svg");
    }

    if n == ".git" {
        return include_str!("icons/folders/folder-git.svg");
    }
    if n == ".github" {
        return include_str!("icons/folders/folder-github.svg");
    }
    if matches!(n, ".vscode" | ".code") {
        return include_str!("icons/folders/folder-vscode.svg");
    }
    if n == ".idea" {
        return include_str!("icons/folders/folder-idea.svg");
    }
    if n == ".cargo" {
        return include_str!("icons/folders/folder-cargo.svg");
    }
    if n == ".rustup" {
        return include_str!("icons/folders/folder-rust.svg");
    }
    if matches!(n, ".config" | ".cfg") {
        return include_str!("icons/folders/folder-config.svg");
    }
    if matches!(
        n,
        ".gemini"
            | ".agents"
            | ".copilot"
            | ".claude"
            | ".grok"
            | ".kimi"
            | ".antigravity-ide"
    ) {
        return include_str!("icons/folders/folder-ai.svg");
    }
    if n == ".ssh" {
        return include_str!("icons/folders/folder-ssh.svg");
    }
    if n == ".local" {
        return include_str!("icons/folders/folder-local.svg");
    }
    if n == ".android" {
        return include_str!("icons/folders/folder-android.svg");
    }
    if n == ".tauri" {
        return include_str!("icons/folders/folder-tauri.svg");
    }
    if matches!(n, ".docker" | ".devcontainer") {
        return include_str!("icons/folders/folder-docker.svg");
    }
    if matches!(n, "node_modules" | ".npm" | ".yarn" | ".pnpm") {
        return include_str!("icons/folders/folder-node.svg");
    }
    if matches!(n, ".venv" | "venv" | "__pycache__" | "env") {
        return include_str!("icons/folders/folder-python.svg");
    }
    if matches!(n, "src" | "source" | "sources" | "lib") {
        return include_str!("icons/folders/folder-code.svg");
    }
    if matches!(
        n,
        "build" | "dist" | "target" | "out" | "bin" | "release" | "debug"
    ) {
        return include_str!("icons/folders/folder-build.svg");
    }
    if matches!(
        n,
        "assets" | "public" | "static" | "res" | "resources" | "icons" | "images" | "img"
    ) {
        return include_str!("icons/folders/folder-assets.svg");
    }

    include_str!("icons/folders/folder.svg")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_and_folder_icons_follow_web_mapping() {
        assert_eq!(file_icon_for("main.rs"), include_str!("icons/file-types/rs.svg"));
        assert_eq!(file_icon_for("photo.JPG"), include_str!("icons/file-types/jpg.svg"));
        assert_eq!(file_icon_for("Cargo.toml"), include_str!("icons/file-types/dot-cargo.svg"));
        assert_eq!(file_icon_for(".gitignore"), include_str!("icons/file-types/dot-git.svg"));
        assert_eq!(file_icon_for("archive.unknown"), include_str!("icons/file-types/file-generic.svg"));
        assert_eq!(
            folder_icon_for("Downloads", "C:\\Users\\x\\Downloads"),
            include_str!("icons/folders/folder-downloads.svg")
        );
        assert_eq!(
            folder_icon_for("node_modules", "C:\\p\\node_modules"),
            include_str!("icons/folders/folder-node.svg")
        );
        assert_eq!(folder_icon_for("src", "C:\\p\\src"), include_str!("icons/folders/folder-code.svg"));
        assert_eq!(
            folder_icon_for("Screenshots", "C:\\p\\Screenshots"),
            include_str!("icons/folders/folder.svg")
        );
        assert!(include_str!("icons/file-types/rs.svg").contains("currentColor"));
    }
}
