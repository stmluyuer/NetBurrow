//! CrossOver 的只读发现与单次启动。只读已知位置和 Steam 安装元数据，
//! 不遍历玩家磁盘、启动 Steam、创建容器或向容器写配置。
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::Command,
};

const SUPPORT: &str = "Contents/SharedSupport/CrossOver";
const DEFAULT_BOTTLES: &str = "Library/Application Support/CrossOver/Bottles";
const ISAAC: &str = "isaac-ng.exe";

/// 三个位置都以 Mac 路径保存。外置盘、多个同名容器和同盘多个游戏库不能只记名字。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Environment {
    pub app: PathBuf,
    pub bottle: PathBuf,
    pub game: PathBuf,
}

#[derive(Default, Debug)]
pub struct Discovery {
    pub apps: Vec<PathBuf>,
    pub bottles: Vec<PathBuf>,
    pub games: Vec<Environment>,
}

/// 仅供本机核对安装位置，不属于设置或连接状态。多份 Steam 可能指向同一外置库。
pub struct SteamSource {
    pub environment: Environment,
    pub steam_dirs: Vec<PathBuf>,
    pub windows_game: String,
}

impl Environment {
    fn check_bottle(&self) -> Result<(), String> {
        if !is_app(&self.app) {
            return Err(crate::text!(
                "没有找到可用的 CrossOver。请选择用来启动 Steam 的 CrossOver.app。",
                "CrossOver not found. Select the CrossOver.app you use for Steam."
            )
            .into());
        }
        if !is_bottle(&self.bottle) {
            return Err(crate::text!(
                "找不到原来的 CrossOver 容器。请连接外置盘或重新选择安装 Steam 的容器。",
                "CrossOver bottle not found. Connect the external drive or reselect the bottle with Steam."
            ).into());
        }
        // CX_BOTTLE_PATH 用冒号分隔多条路径；不能将一个目录误拆成两处搜索范围。
        if self.bottle.parent().is_none_or(|p| {
            p.components().any(|c| {
                matches!(
                    c, std::path::Component::Normal(name) if name.to_string_lossy().contains(':')
                )
            })
        }) {
            return Err(crate::text!(
                "容器所在目录包含冒号，CrossOver 无法唯一定位它。请检查容器目录。",
                "The bottle folder contains a colon. Check the bottle location in CrossOver."
            )
            .into());
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        self.check_bottle()?;
        if !self.game.is_absolute()
            || !self.game.is_file()
            || !self
                .game
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case(ISAAC))
        {
            return Err(crate::text!(
                "找不到以撒。请确认游戏磁盘已连接，或重新选择 isaac-ng.exe。",
                "Isaac not found. Connect the game drive or reselect isaac-ng.exe."
            )
            .into());
        }
        // Z: 通常能访问整台 Mac；可见并不等于这是启动游戏的那份容器。
        if let Some(owner) = self
            .game
            .ancestors()
            .find(|p| p.ends_with("drive_c"))
            .and_then(Path::parent)
            .filter(|p| is_bottle(p))
            && !same_location(owner, &self.bottle)
        {
            return Err(crate::text!(
                "游戏在另一个容器中。请选择运行该游戏的 Steam 容器。",
                "The game is in a different bottle. Select the Steam bottle that runs this game."
            )
            .into());
        }
        crate::process::validate_x86_image(&self.game).map_err(|_| crate::text!(
            "无法读取 32 位游戏程序，请从 Windows Steam 的忏悔+ 安装目录选择 isaac-ng.exe。",
            "Cannot read the 32-bit game. Select isaac-ng.exe from the Windows Steam installation of Repentance+."
        ).to_owned())?;
        self.windows_path(&self.game)?;
        Ok(())
    }

    /// 只按所选容器的已有盘符转换；不要假设外置盘或主目录一定映射为某个固定盘符。
    pub fn windows_path(&self, path: &Path) -> Result<String, String> {
        DriveMap::read(&self.bottle).to_windows(path).ok_or_else(|| crate::text!(
            "所选容器无法访问此位置。请检查游戏磁盘，或把 NetBurrow 移到“应用程序”后重试。",
            "This bottle cannot access the location. Check the game drive or move NetBurrow to Applications and retry."
        ).to_owned())
    }

    /// 同一个外置盘可能同时是 D: 和 Z:\Volumes\…。进程路径以 Steam 库
    /// 实际登记的盘符为准；手选的未登记目录才回退到常规文件映射。
    pub fn windows_game_path(&self) -> Result<String, String> {
        let drives = DriveMap::read(&self.bottle);
        installed_games(&self.bottle, &drives)
            .into_iter()
            .find(|(path, _)| same_location(path, &self.game))
            .map_or_else(|| self.windows_path(&self.game), |(_, dos)| Ok(dos))
    }

    /// 用于手动导入时转换旧的游戏路径；转换成功并不代表文件仍然存在。
    pub fn mac_path(&self, windows: &str) -> Option<PathBuf> {
        DriveMap::read(&self.bottle).to_mac(windows)
    }

    /// 直接把绝对程序名和后续参数交给 CrossOver，不经 shell、start 或按文件名搜索。
    /// 使用调用者的 stdio 设置；不要求 CrossOver GUI 正在前台。
    pub fn command(&self, exe: &Path) -> Result<Command, String> {
        self.check_bottle()?;
        let mut cmd = Command::new(self.app.join(SUPPORT).join("bin/wine"));
        cmd.env("CX_BOTTLE_PATH", self.bottle.parent().unwrap())
            .env_remove("WINEPREFIX")
            .env_remove("CX_BOTTLE")
            .arg("--bottle")
            .arg(self.bottle.file_name().unwrap())
            .arg("--")
            .arg(self.windows_path(exe)?)
            .current_dir(self.bottle.join("drive_c"));
        Ok(cmd)
    }
}

fn same_location(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

fn add_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.iter().any(|existing| same_location(existing, &path)) {
        paths.push(path);
    }
}

fn is_app(app: &Path) -> bool {
    let wine = app.join(SUPPORT).join("bin/wine");
    if !app.is_absolute() || !app.join("Contents/Info.plist").is_file() || !wine.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if !wine
            .metadata()
            .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
        {
            return false;
        }
    }
    true
}

fn is_bottle(dir: &Path) -> bool {
    dir.is_absolute()
        && dir.file_name().is_some()
        && dir.join("drive_c").is_dir()
        && dir.join("cxbottle.conf").is_file()
}

fn children(dir: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
}

/// 真实文件系统中的软链接可能使同一路径既可经 C:，又可经其他盘符访问。
/// 优先使用更具体的盘符，并保留 Steam 在 drive_c 下的逻辑路径。
struct DriveMap(Vec<(char, PathBuf)>);

impl DriveMap {
    fn read(bottle: &Path) -> Self {
        let mut drives = Vec::new();
        if bottle.is_absolute() {
            for path in children(&bottle.join("dosdevices")) {
                let name = path.file_name().unwrap().to_string_lossy();
                if let [letter, b':'] = name.as_bytes()
                    && letter.is_ascii_alphabetic()
                    && let Ok(root) = path.canonicalize()
                {
                    drives.push((letter.to_ascii_uppercase() as char, root));
                }
            }
            let c = bottle.join("drive_c");
            if !drives.iter().any(|(letter, _)| *letter == 'C') && c.is_dir() {
                drives.push(('C', c));
            }
        }
        Self::new(drives)
    }

    fn new(mut drives: Vec<(char, PathBuf)>) -> Self {
        drives
            .sort_by_key(|(letter, root)| (std::cmp::Reverse(root.components().count()), *letter));
        Self(drives)
    }

    fn to_windows(&self, path: &Path) -> Option<String> {
        if !path.is_absolute() {
            return None;
        }
        let real = path.canonicalize().ok()?;
        for (letter, root) in &self.0 {
            if let Ok(tail) = path.strip_prefix(root).or_else(|_| real.strip_prefix(root)) {
                let mut dos = format!("{letter}:");
                for component in tail.iter() {
                    let name = component.to_str()?;
                    if name == ".." || name.contains([':', '\\']) {
                        return None;
                    }
                    dos.push('\\');
                    dos.push_str(name);
                }
                return Some(dos);
            }
        }
        None
    }

    fn to_mac(&self, path: &str) -> Option<PathBuf> {
        let [letter, b':', b'/' | b'\\', ..] = path.as_bytes() else {
            return None;
        };
        let (_, root) = self
            .0
            .iter()
            .find(|(l, _)| *l == letter.to_ascii_uppercase() as char)?;
        let mut mac = root.clone();
        for part in path[3..].split(['\\', '/']) {
            if part == ".." || part.contains([':', '\0']) {
                return None;
            }
            if !part.is_empty() {
                mac.push(part);
            }
        }
        Some(mac)
    }
}

fn metadata_lines(path: &Path, limit: u64) -> impl Iterator<Item = String> {
    fs::File::open(path)
        .ok()
        .into_iter()
        .flat_map(move |f| BufReader::new(f.take(limit)).lines().map_while(Result::ok))
}

// 仅提取跨库路径和本游戏安装目录；不读 loginusers.vdf、账号或存档。
fn steam_paths(bottle: &Path, drives: &DriveMap) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut candidate = |root: PathBuf| {
        if root.join("steam.exe").is_file() || root.join("Steam.exe").is_file() {
            add_unique(&mut roots, root);
        }
    };
    for dir in ["Program Files (x86)/Steam", "Program Files/Steam", "Steam"] {
        candidate(bottle.join("drive_c").join(dir));
    }
    // Steam 本身也可能安装在外置盘：只取 Wine 注册表里 Steam 的安装位置。
    for filename in ["user.reg", "system.reg"] {
        let mut in_steam = false;
        for line in metadata_lines(&bottle.join(filename), 16 * 1024 * 1024) {
            if let Some(section) = line.strip_prefix('[').and_then(|s| s.split(']').next()) {
                in_steam = section.eq_ignore_ascii_case(r"Software\\Valve\\Steam")
                    || section.eq_ignore_ascii_case(r"Software\\Wow6432Node\\Valve\\Steam");
            } else if in_steam && let Some((key, value)) = line.split_once('=') {
                let key = key.trim_matches('"');
                if (key.eq_ignore_ascii_case("SteamPath")
                    || key.eq_ignore_ascii_case("InstallPath"))
                    && let Some(dir) = drives.to_mac(value.trim_matches('"'))
                {
                    candidate(dir);
                }
            }
        }
    }
    roots
}

fn vdf_pairs(path: &Path) -> impl Iterator<Item = (String, String)> {
    metadata_lines(path, 2 * 1024 * 1024).filter_map(|line| {
        let mut tokens = line.trim_start().strip_prefix('"')?.split('"');
        let key = tokens.next()?;
        if !tokens.next()?.trim().is_empty() {
            return None;
        }
        Some((key.to_owned(), tokens.next()?.replace("\\\\", "\\")))
    })
}

fn installed_games(bottle: &Path, drives: &DriveMap) -> Vec<(PathBuf, String)> {
    steam_games(bottle, drives)
        .into_iter()
        .map(|game| (game.file, game.windows_path))
        .collect()
}

struct SteamGame {
    file: PathBuf,
    windows_path: String,
    steam_dirs: Vec<PathBuf>,
}

fn steam_games(bottle: &Path, drives: &DriveMap) -> Vec<SteamGame> {
    let mut libraries: Vec<(PathBuf, String, Vec<PathBuf>)> = Vec::new();
    for steam in steam_paths(bottle, drives) {
        // 保留最先登记的盘符，与接入时的路径选择一致；共享库只读一次。
        let mut register = |root: PathBuf, dos: String| {
            if let Some((_, _, owners)) = libraries
                .iter_mut()
                .find(|(path, _, _)| same_location(path, &root))
            {
                add_unique(owners, steam.clone());
            } else {
                libraries.push((root, dos, vec![steam.clone()]));
            }
        };
        for file in ["steamapps/libraryfolders.vdf", "config/libraryfolders.vdf"] {
            for (key, value) in vdf_pairs(&steam.join(file)) {
                // 新版的 path 字段和旧版的编号库条目。
                if (key.eq_ignore_ascii_case("path") || key.parse::<u32>().is_ok())
                    && let Some(root) = drives.to_mac(&value)
                    && root.join("steamapps").is_dir()
                {
                    register(root, value.replace('/', "\\"));
                }
            }
        }
        if let Some(dos) = drives.to_windows(&steam) {
            register(steam.clone(), dos);
        }
    }
    let mut games: Vec<SteamGame> = Vec::new();
    for (root, dos, steam_dirs) in libraries {
        let apps = root.join("steamapps");
        let name = vdf_pairs(&apps.join("appmanifest_250900.acf"))
            .find(|(key, value)| {
                key.eq_ignore_ascii_case("installdir")
                    && !value.is_empty()
                    && !value.contains(['/', '\\', ':'])
                    && value != ".."
                    && value != "."
            })
            .map(|(_, value)| value)
            .unwrap_or_else(|| "The Binding of Isaac Rebirth".to_owned());
        let game = apps.join("common").join(&name).join(ISAAC);
        if !game.is_file() {
            continue;
        }
        if let Some(other) = games.iter_mut().find(|g| same_location(&g.file, &game)) {
            for dir in steam_dirs {
                add_unique(&mut other.steam_dirs, dir);
            }
        } else {
            games.push(SteamGame {
                file: game,
                windows_path: format!(
                    r"{}\steamapps\common\{name}\{ISAAC}",
                    dos.trim_end_matches('\\')
                ),
                steam_dirs,
            });
        }
    }
    games
}

fn bottle_setting() -> Option<String> {
    // 通过系统工具读取单一键，兼容二进制 plist 与尚未落盘的偏好。
    let output = Command::new("/usr/bin/defaults")
        .args(["read", "com.codeweavers.CrossOver", "BottleDir"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?;
    let value = value.trim_end_matches(['\r', '\n']);
    (!value.is_empty()).then(|| value.to_owned())
}

fn bottle_roots(app: &Path, home: &Path, setting: Option<&str>) -> Vec<PathBuf> {
    let config = app.join(SUPPORT).join("etc/CrossOver.conf");
    let configured = metadata_lines(&config, 1024 * 1024).find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim().trim_matches('"') == "CX_BOTTLE_PATH")
            .then(|| value.trim().trim_matches('"').to_owned())
    });
    let user = env::var("USER").unwrap_or_default();
    let mut roots: Vec<_> = configured
        .as_deref()
        .filter(|value| !value.is_empty())
        .or(setting)
        .into_iter()
        .flat_map(|paths| paths.split(':'))
        .filter_map(|s| {
            let s = s
                .replace("${USER}", &user)
                .replace("{USER}", &user)
                .replace("${HOME}", &home.to_string_lossy())
                .replace("$HOME", &home.to_string_lossy());
            let path = s
                .strip_prefix("~/")
                .map(|p| home.join(p))
                .unwrap_or_else(|| PathBuf::from(&s));
            path.is_absolute().then_some(path)
        })
        .collect();
    if roots.is_empty() {
        roots.push(home.join(DEFAULT_BOTTLES));
    }
    roots
}

/// 建议在后台调用；只扫描应用目录、容器目录的一层以及 Steam 明确登记的库。
/// 手动选过的非标准位置与自动候选一并校验。路径失效时保留其他候选供用户修复。
pub fn discover(preferred: Option<&Environment>) -> Discovery {
    discover_with_sources(preferred).0
}

/// 在同一次后台发现中返回与每份游戏匹配的 Steam 目录。手选位置可能没有匹配项。
pub fn discover_with_sources(preferred: Option<&Environment>) -> (Discovery, Vec<SteamSource>) {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    discover_at(
        preferred,
        home.as_deref(),
        bottle_setting().as_deref(),
        Path::new("/Applications"),
    )
}

fn discover_at(
    preferred: Option<&Environment>,
    home: Option<&Path>,
    setting: Option<&str>,
    system_apps: &Path,
) -> (Discovery, Vec<SteamSource>) {
    let mut found = Discovery::default();
    let mut sources = Vec::new();
    let mut app_dirs = vec![system_apps.to_owned()];
    if let Some(home) = home {
        app_dirs.push(home.join("Applications"));
        let app = home.join("CrossOver.app");
        if is_app(&app) {
            add_unique(&mut found.apps, app);
        }
    }
    for dir in app_dirs {
        for path in children(&dir) {
            let name = path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_ascii_lowercase();
            if name.starts_with("crossover") && name.ends_with(".app") && is_app(&path) {
                add_unique(&mut found.apps, path);
            }
        }
    }
    if let Some(env) = preferred {
        if is_app(&env.app) {
            add_unique(&mut found.apps, env.app.clone());
        }
        if is_bottle(&env.bottle) {
            add_unique(&mut found.bottles, env.bottle.clone());
        }
    }
    found.apps.sort();
    for app in &found.apps {
        let mut bottles = Vec::new();
        if let Some(home) = home {
            for root in bottle_roots(app, home, setting) {
                for path in children(&root).filter(|path| is_bottle(path)) {
                    add_unique(&mut bottles, path);
                }
            }
        }
        if let Some(env) = preferred
            && is_bottle(&env.bottle)
            && (same_location(&env.app, app)
                || (env.app.as_os_str().is_empty() && found.apps.len() == 1))
        {
            add_unique(&mut bottles, env.bottle.clone());
        }
        for bottle in bottles {
            add_unique(&mut found.bottles, bottle.clone());
            for game in steam_games(&bottle, &DriveMap::read(&bottle)) {
                let mut candidate = Environment {
                    app: app.clone(),
                    bottle: bottle.clone(),
                    game: game.file,
                };
                // Finder 可能返回软链接所指的真实路径，Steam 则保存逻辑库路径。
                // 保持上次选择的写法，避免同一安装再次被当作失效或多份游戏。
                if let Some(saved) = preferred
                    && same_location(&saved.app, &candidate.app)
                    && same_location(&saved.bottle, &candidate.bottle)
                    && same_location(&saved.game, &candidate.game)
                {
                    candidate.clone_from(saved);
                }
                if candidate.validate().is_ok() {
                    sources.push(SteamSource {
                        environment: candidate.clone(),
                        steam_dirs: game.steam_dirs,
                        windows_game: game.windows_path,
                    });
                    found.games.push(candidate);
                }
            }
            // 手选文件即便可经盘符访问，也不能当作 Steam 库已匹配。
            if let Some(saved) = preferred
                && same_location(&saved.app, app)
                && same_location(&saved.bottle, &bottle)
                && !found.games.contains(saved)
                && saved.validate().is_ok()
            {
                found.games.push(saved.clone());
            }
        }
    }
    found.bottles.sort();
    found
        .games
        .sort_by(|a, b| (&a.app, &a.bottle, &a.game).cmp(&(&b.app, &b.bottle, &b.game)));
    (found, sources)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root = env::temp_dir().join(format!("netburrow-cx-{}", getrandom::u64().unwrap()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn file(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn multiple_bottles_keep_identity_and_moved_selection_is_not_reused() {
        let home = Fixture::new();
        let apps = home.0.join("Applications");
        let app = apps.join("CrossOver.app");
        let wine = app.join(SUPPORT).join("bin/wine");
        file(&app.join("Contents/Info.plist"), b"");
        file(&wine, b"");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&wine, fs::Permissions::from_mode(0o700)).unwrap();
        }
        // 仅构造 PE32 文件头；测试不会执行任何程序。
        let mut pe = [0; 90];
        pe[..2].copy_from_slice(b"MZ");
        pe[60] = 64;
        pe[64..70].copy_from_slice(b"PE\0\0\x4c\x01");
        pe[88..].copy_from_slice(b"\x0b\x01");
        for name in ["旧 Steam", "新 Steam"] {
            let bottle = home.0.join(DEFAULT_BOTTLES).join(name);
            file(&bottle.join("cxbottle.conf"), b"");
            let steam = bottle.join("drive_c/Program Files (x86)/Steam");
            file(&steam.join("steam.exe"), b"");
            file(
                &steam.join("steamapps/common/The Binding of Isaac Rebirth/isaac-ng.exe"),
                &pe,
            );
        }
        let scan = |preferred| discover_at(preferred, Some(&home.0), None, &apps).0;
        let choices = scan(None).games;
        assert_eq!(choices.len(), 2);
        let mut selected = choices[0].clone();
        assert_eq!(
            selected.mac_path(&selected.windows_path(&selected.game).unwrap()),
            Some(selected.game.clone())
        );
        selected.game = choices[1].game.clone();
        assert!(selected.validate().is_err());
        fs::rename(&choices[0].game, choices[0].game.with_extension("bak")).unwrap();
        assert_eq!(scan(Some(&choices[0])).games, choices[1..]);
    }

    #[test]
    fn external_steam_library_resolves_using_the_bottles_drive_letter() {
        let home = Fixture::new();
        let bottle = home.0.join("Steam");
        let steam = bottle.join("drive_c/Games/Steam");
        file(
            &bottle.join("user.reg"),
            br#"[Software\\Valve\\Steam] 123
"SteamPath"="C:/Games/Steam""#,
        );
        file(&steam.join("steam.exe"), b"");
        file(
            &steam.join("steamapps/libraryfolders.vdf"),
            r#""path" "Z:\\移动硬盘\\游戏 库"
"1" "D:\\游戏 库"
"path" "E:\\Offline""#
                .as_bytes(),
        );
        let drive = home.0.join("移动硬盘");
        let library = drive.join("游戏 库/steamapps");
        file(
            &library.join("appmanifest_250900.acf"),
            br#""installdir" "Isaac Custom""#,
        );
        let game = library.join("common/Isaac Custom/isaac-ng.exe");
        file(&game, b"");
        let drives = DriveMap::new(vec![
            ('Z', home.0.clone()),
            ('C', bottle.join("drive_c")),
            ('D', drive),
        ]);
        assert_eq!(
            installed_games(&bottle, &drives),
            [(
                game.clone(),
                r"Z:\移动硬盘\游戏 库\steamapps\common\Isaac Custom\isaac-ng.exe".to_owned()
            )]
        );
        assert_eq!(
            drives.to_windows(&game).unwrap(),
            r"D:\游戏 库\steamapps\common\Isaac Custom\isaac-ng.exe"
        );
        assert!(drives.to_mac(r"D:\..\unrelated").is_none());
        assert!(drives.to_mac(r"E:\Offline").is_none());
    }
}
