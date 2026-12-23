//! Exécution des programmes : C/C++ compilés puis lancés, Java compilé (tous les .java du dossier),
//! scripts confiés à leur interpréteur. La sortie arrive par un canal, la saisie part sur stdin.
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError};
use std::time::{Duration, Instant};

pub enum Out {
    Stdout(String),
    Stderr(String),
}

/// Un programme lancé (sur cet ordinateur ou sur une machine distante).
pub trait Proc {
    fn try_recv(&mut self) -> Option<Out>;
    fn write(&mut self, text: &str);
    fn kill(&mut self);
    fn poll_exit(&mut self) -> Option<Option<i32>>;
    fn finished(&self) -> bool;
}

pub struct Running {
    child: Child,
    stdin: Option<ChildStdin>,
    pub rx: Receiver<Out>,
    pub finished: bool,
    /// le programme est terminé (code, heure) mais sa sortie n'est pas encore entièrement lue
    exited: Option<(Option<i32>, Instant)>,
    /// plus rien à lire : sorties fermées
    drained: bool,
}

/// Petit fichier C compilé avec le programme : la sortie s'affiche tout de suite (sinon les
/// printf n'arrivent qu'à la fin quand la sortie n'est pas un terminal).
const NOBUF_C: &str = "#include <stdio.h>\n__attribute__((constructor)) static void studentcode_nobuf(void) {\n    \
    setvbuf(stdout, NULL, _IONBF, 0);\n    setvbuf(stderr, NULL, _IONBF, 0);\n}\n";

pub fn which(cmd: &str) -> Option<PathBuf> {
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT").unwrap_or(".EXE;.CMD;.BAT".into()).split(';').map(|s| s.to_lowercase()).collect()
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&std::env::var_os("PATH")?) {
        for e in &exts {
            let p = dir.join(format!("{cmd}{e}"));
            if p.is_file() {
                if cfg!(windows) && p.to_string_lossy().contains("WindowsApps") && cmd.starts_with("python") {
                    continue; // faux python de Windows qui ouvre le Microsoft Store
                }
                return Some(p);
            }
        }
    }
    None
}

/// Commande qui lance Python sur cet ordinateur.
pub fn python() -> Option<Vec<String>> {
    // interpréteur choisi dans les Paramètres (« /usr/bin/python3.12 », « py -3.11 »…)
    let chosen = crate::settings::globals().python;
    if !chosen.is_empty() {
        let v = command_words(&chosen);
        if v.first().map(|c| command_exists(c)).unwrap_or(false) { return Some(v); }
    }
    if cfg!(windows) {
        if which("py").is_some() {
            return Some(vec!["py".into(), "-3".into()]);
        }
        if which("python").is_some() {
            return Some(vec!["python".into()]);
        }
        None
    } else {
        which("python3").map(|_| vec!["python3".into()]).or_else(|| which("python").map(|_| vec!["python".into()]))
    }
}

pub const PYTHON_MISSING: &str = "Python est introuvable. Installe-le (python.org, en cochant « Add python.exe to PATH » \
    sous Windows, ou sudo apt install python3 sous Linux), puis relance SCode.";

fn build_dir(folder: &Path) -> PathBuf {
    let mut h: u64 = 1469598103934665603;
    for b in folder.to_string_lossy().bytes() {
        h = (h ^ b as u64).wrapping_mul(1099511628211);
    }
    std::env::temp_dir().join("studentcode-build").join(format!("{:010x}", h & 0xff_ffff_ffff))
}

fn java_package(path: &Path) -> String {
    let src = std::fs::read_to_string(path).unwrap_or_default();
    for line in src.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("package ") {
            return format!("{}.", rest.split(';').next().unwrap_or("").trim());
        }
        if t.starts_with("import ") || t.starts_with("public ") || t.starts_with("class ") {
            break;
        }
    }
    String::new()
}

#[cfg(not(windows))]
fn q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
#[cfg(windows)]
fn q(s: &str) -> String {
    if s.is_empty() || s.contains([' ', '\t', '&', '(', ')', '^', ',', ';']) { format!("\"{s}\"") } else { s.to_string() }
}

/// Ligne de commande (bash sous Linux, cmd sous Windows) qui exécute `path`, ou un message
/// qui explique ce qui manque.
pub fn command_line(path: &Path, args: &[String], python_cmd: Option<&[String]>) -> Result<String, String> {
    let folder = path.parent().unwrap_or(Path::new(".")).to_path_buf();
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let stem = path.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let build = build_dir(&folder);
    let extra: String = args.iter().map(|a| format!(" {}", q(a))).collect();
    let need = |tool: &str, help: &str| -> Result<(), String> {
        if which(tool).is_none() { Err(format!("« {tool} » est introuvable. {help}")) } else { Ok(()) }
    };
    let cd = if cfg!(windows) { format!("cd /d {}", q(&folder.to_string_lossy())) } else { format!("cd {}", q(&folder.to_string_lossy())) };
    let gcc_help = if cfg!(windows) {
        "Installe MinGW-w64 (par exemple avec MSYS2 : https://www.msys2.org) et ajoute son dossier bin au PATH."
    } else {
        "Installe-le avec : sudo apt install build-essential"
    };
    let java_help = if cfg!(windows) { "Installe un JDK, par exemple Temurin : https://adoptium.net" } else {
        "Installe-le avec : sudo apt install default-jdk" };
    match ext.as_str() {
        "c" | "cpp" | "cc" | "cxx" => {
            let cc = if ext == "c" { "gcc" } else { "g++" };
            need(cc, gcc_help)?;
            std::fs::create_dir_all(&build).map_err(|e| e.to_string())?;
            let helper = build.join("studentcode_nobuf.c");
            let _ = std::fs::write(&helper, NOBUF_C);
            let exe = build.join(if cfg!(windows) { format!("{stem}.exe") } else { stem.clone() });
            let (exe_s, helper_s) = (exe.to_string_lossy().to_string(), helper.to_string_lossy().to_string());
            // les bibliothèques à lier : raylib, maths… (projets simples sans Makefile)
            let src = std::fs::read_to_string(path).unwrap_or_default();
            let mut libs = String::from(" -lm");
            if src.contains("raylib.h") {
                libs = if cfg!(windows) { " -lraylib -lopengl32 -lgdi32 -lwinmm".into() } else { " -lraylib -lGL -lm -lpthread -ldl -lrt -lX11".into() };
            }
            if cfg!(windows) && !src.contains("raylib.h") { libs.clear(); }
            Ok(format!("{cd} && {cc} -Wall -g {} {} -o {}{libs} && {}{extra}", q(&name), q(&helper_s), q(&exe_s), q(&exe_s)))
        }
        "java" => {
            need("javac", java_help)?;
            std::fs::create_dir_all(&build).map_err(|e| e.to_string())?;
            let b = q(&build.to_string_lossy());
            Ok(format!("{cd} && javac -d {b} *.java && java -cp {b} {}{stem}{extra}", java_package(path)))
        }
        "py" | "pyw" => {
            let py = python_cmd.ok_or(PYTHON_MISSING.to_string())?;
            Ok(format!("{cd} && {} -u {}{extra}", py.iter().map(|a| q(a)).collect::<Vec<_>>().join(" "), q(&name)))
        }
        "js" | "mjs" => { need("node", "Installe Node.js : https://nodejs.org")?; Ok(format!("{cd} && node {}{extra}", q(&name))) }
        "rs" => { need("rustc", "Installe Rust : https://rustup.rs")?;
            let exe = build.join(&stem); std::fs::create_dir_all(&build).map_err(|e| e.to_string())?;
            let e = q(&exe.to_string_lossy());
            Ok(format!("{cd} && rustc -g {} -o {e} && {e}{extra}", q(&name))) }
        "go" => { need("go", "Installe Go : https://go.dev")?; Ok(format!("{cd} && go run {}{extra}", q(&name))) }
        "sh" | "bash" => { need("bash", "")?; Ok(format!("{cd} && bash {}{extra}", q(&name))) }
        "pl" => Ok(format!("{cd} && perl {}{extra}", q(&name))),
        "rb" => Ok(format!("{cd} && ruby {}{extra}", q(&name))),
        "lua" => Ok(format!("{cd} && lua {}{extra}", q(&name))),
        "php" => Ok(format!("{cd} && php {}{extra}", q(&name))),
        "bat" | "cmd" if cfg!(windows) => Ok(format!("{cd} && call {}{extra}", q(&name))),
        "ps1" => Ok(format!("{cd} && powershell -NoProfile -ExecutionPolicy Bypass -File {}{extra}", q(&name))),
        _ if name.eq_ignore_ascii_case("makefile") => { need("make", gcc_help)?; Ok(format!("{cd} && make")) }
        _ => Err("Je ne sais pas exécuter ce type de fichier.".into()),
    }
}

/// Commande système qui exécute une ligne de shell.
pub fn shell(line: &str, cwd: &Path) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new(std::env::var("COMSPEC").unwrap_or("cmd.exe".into()));
        c.raw_arg(format!("/d /s /c \"{line}\""));
        c.creation_flags(0x0800_0000); // pas de fenêtre de console
        c.current_dir(cwd);
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new("bash");
        c.arg("-c").arg(line).current_dir(cwd);
        c
    }
}

/// Lance le programme ; l'écran est redessiné à chaque morceau de sortie, même sans toucher la souris.
pub fn spawn(mut cmd: Command, ctx: &eframe::egui::Context) -> std::io::Result<Running> {
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.env("PYTHONUNBUFFERED", "1").env("PYTHONIOENCODING", "utf-8");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0); // pour pouvoir arrêter le programme et tout ce qu'il a lancé
    }
    let mut child = cmd.spawn()?;
    // canal borné : un programme qui écrit sans fin attend l'affichage au lieu de remplir la mémoire
    let (tx, rx) = sync_channel(64);
    pump(child.stdout.take().unwrap(), tx.clone(), false, ctx.clone());
    pump(child.stderr.take().unwrap(), tx, true, ctx.clone());
    let stdin = child.stdin.take();
    Ok(Running { child, stdin, rx, finished: false, exited: None, drained: false })
}

fn pump(mut r: impl Read + Send + 'static, tx: SyncSender<Out>, err: bool, ctx: eframe::egui::Context) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let mut utf8 = Utf8Chunks::default();
        let out = |t: String| tx.send(if err { Out::Stderr(t) } else { Out::Stdout(t) }).is_ok();
        loop {
            match r.read(&mut buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let text = utf8.push(&buf[..n]);
                    if !text.is_empty() && !out(text) { break; } // arrêté : plus personne ne lit
                    ctx.request_repaint_after(Duration::from_millis(20));
                }
            }
        }
        let rest = utf8.end();
        if !rest.is_empty() { out(rest); }
        drop(tx);
        ctx.request_repaint();
    });
}

/// Texte reçu par morceaux : un caractère UTF-8 coupé en deux attend sa suite.
#[derive(Default)]
pub struct Utf8Chunks(Vec<u8>);

impl Utf8Chunks {
    pub fn push(&mut self, data: &[u8]) -> String {
        self.0.extend_from_slice(data);
        // début d'un caractère incomplet dans les 3 derniers octets
        let n = self.0.len();
        let mut cut = n;
        for k in (n.saturating_sub(3)..n).rev() {
            let b = self.0[k];
            if b & 0xc0 == 0x80 { continue; }
            let want = match b { 0xc2..=0xdf => 2, 0xe0..=0xef => 3, 0xf0..=0xf4 => 4, _ => 1 };
            if k + want > n { cut = k; }
            break;
        }
        let text = String::from_utf8_lossy(&self.0[..cut]).to_string();
        self.0.drain(..cut);
        text
    }
    /// Octets restés seuls à la fin.
    pub fn end(&mut self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut self.0)).to_string()
    }
}

/// Commande choisie dans les Paramètres → programme et arguments. Le chemin peut contenir des espaces
/// (« C:\\Program Files\\… ») et commencer par « ~/ ».
pub fn command_words(s: &str) -> Vec<String> {
    let home = |p: &str| match (p.strip_prefix("~/"), directories::BaseDirs::new()) {
        (Some(r), Some(b)) => b.home_dir().join(r).to_string_lossy().to_string(),
        _ => p.to_string(),
    };
    let whole = home(s.trim());
    if Path::new(&whole).is_file() { return vec![whole]; }
    let mut v = split_args(s);
    if let Some(c) = v.first_mut() { *c = home(c); }
    v
}

pub fn command_exists(cmd: &str) -> bool {
    Path::new(cmd).is_file() || which(cmd).is_some()
}

/// Découpe une ligne d'arguments comme un shell : « "Jean Paul" 3 » donne deux arguments.
pub fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match quote {
            Some(q) if c == q => quote = None,
            None if c == '"' || c == '\'' => { quote = Some(c); cur.get_or_insert_with(String::new); }
            None if c.is_whitespace() => out.extend(cur.take()),
            // \" et \' : guillemet ordinaire (les autres \ sont gardés : chemins Windows)
            _ if c == '\\' && quote != Some('\'') && matches!(it.peek(), Some('"' | '\'')) => cur.get_or_insert_with(String::new).push(it.next().unwrap()),
            _ => cur.get_or_insert_with(String::new).push(c),
        }
    }
    out.extend(cur);
    out
}

impl Proc for Running {
    fn try_recv(&mut self) -> Option<Out> {
        match self.rx.try_recv() {
            Ok(o) => Some(o),
            Err(e) => { self.drained |= e == TryRecvError::Disconnected; None }
        }
    }
    fn write(&mut self, text: &str) {
        Running::write(self, text)
    }
    fn kill(&mut self) {
        Running::kill(self)
    }
    fn poll_exit(&mut self) -> Option<Option<i32>> {
        Running::poll_exit(self)
    }
    fn finished(&self) -> bool {
        self.finished
    }
}

impl Running {
    pub fn write(&mut self, text: &str) {
        if let Some(s) = self.stdin.as_mut() {
            let _ = s.write_all(text.as_bytes());
            let _ = s.flush();
        }
    }

    /// Code de sortie si le programme est terminé et sa sortie entièrement lue. Un programme resté en
    /// arrière-plan peut garder la sortie ouverte : on ne l'attend pas plus d'un instant.
    pub fn poll_exit(&mut self) -> Option<Option<i32>> {
        if self.finished {
            return None;
        }
        if self.exited.is_none() {
            if let Ok(Some(st)) = self.child.try_wait() { self.exited = Some((st.code(), Instant::now())); }
        }
        let (code, at) = self.exited?;
        if !self.drained && at.elapsed() < Duration::from_millis(400) { return None; }
        self.finished = true;
        Some(code)
    }

    pub fn kill(&mut self) {
        let pid = self.child.id();
        #[cfg(unix)]
        {
            let _ = Command::new("kill").arg("-KILL").arg(format!("-{pid}")).status();
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let _ = Command::new("taskkill").args(["/F", "/T", "/PID", &pid.to_string()])
                .creation_flags(0x0800_0000).status();
        }
        let _ = self.child.kill();
        let _ = self.child.wait(); // sinon il reste un processus « zombie »
    }
}

/// Retire les séquences de couleur ANSI d'un texte de sortie.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            if it.peek() == Some(&'[') {
                it.next();
                while let Some(&n) = it.peek() {
                    it.next();
                    if n.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        if c != '\r' {
            out.push(c);
        }
    }
    out
}

fn sq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Commande bash qui exécute un fichier sur une machine Linux distante (SSH).
pub fn remote_command(path: &str, args: &[String]) -> Option<String> {
    let (folder, name) = path.rsplit_once('/').map(|(a, b)| (if a.is_empty() { "/" } else { a }, b)).unwrap_or((".", path));
    let (stem, ext) = name.rsplit_once('.').map(|(s, e)| (s, e.to_lowercase())).unwrap_or((name, String::new()));
    let extra: String = args.iter().map(|a| format!(" {}", sq(a))).collect();
    let out = format!("/tmp/studentcode-build-$(id -u)/{}", folder.replace('/', "_"));
    // affichage immédiat des printf si stdbuf existe sur la machine
    let nobuf = "$(command -v stdbuf >/dev/null 2>&1 && echo stdbuf -o0 -e0) ";
    let cd = format!("cd {}", sq(folder));
    let line = match ext.as_str() {
        "py" => format!("{cd} && exec python3 -u {}{extra}", sq(name)),
        "sh" | "bash" => format!("{cd} && exec bash {}{extra}", sq(name)),
        "pl" => format!("{cd} && exec perl {}{extra}", sq(name)),
        "rb" => format!("{cd} && exec ruby {}{extra}", sq(name)),
        "js" => format!("{cd} && exec node {}{extra}", sq(name)),
        "c" | "cpp" | "cc" | "cxx" => {
            let cc = if ext == "c" { "gcc" } else { "g++" };
            format!("{cd} && mkdir -p \"{out}\" && {cc} -Wall -g {} -o \"{out}/{stem}\" -lm && exec {nobuf}\"{out}/{stem}\"{extra}", sq(name))
        }
        "java" => format!("{cd} && mkdir -p \"{out}\" && javac -d \"{out}\" *.java && \
            pkg=$(sed -n 's/^[[:space:]]*package[[:space:]]\\+\\([A-Za-z0-9_.]*\\)[[:space:]]*;.*/\\1./p' {} | head -1) && \
            exec java -cp \"{out}\" \"${{pkg}}{stem}\"{extra}", sq(name)),
        _ if name.eq_ignore_ascii_case("makefile") => format!("{cd} && make"),
        _ => return None,
    };
    Some(line)
}

/// Version de Python (« Python 3.12.3 (venv) »), cherchée une fois en arrière-plan pour la barre d'état.
pub static PY_VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn detect_python_version(ctx: eframe::egui::Context) {
    std::thread::spawn(move || {
        let Some(py) = python() else { return };
        if py.is_empty() { return; }
        let mut c = std::process::Command::new(&py[0]);
        c.args(&py[1..]).args(["-c", "import sys;print(sys.version.split()[0], sys.prefix != sys.base_prefix)"]);
        #[cfg(windows)]
        { use std::os::windows::process::CommandExt; c.creation_flags(0x0800_0000); }
        if let Ok(o) = c.output() {
            let out = String::from_utf8_lossy(&o.stdout).to_string();
            let mut it = out.split_whitespace();
            if let Some(v) = it.next() {
                let venv = if it.next() == Some("True") || std::env::var_os("VIRTUAL_ENV").is_some() { " (venv)" } else { "" };
                let _ = PY_VERSION.set(format!("Python {v}{venv}"));
                ctx.request_repaint();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_like_a_shell() {
        assert_eq!(split_args(r#"3 "Jean Paul"  'a b' c"d e" "" \"x"#), ["3", "Jean Paul", "a b", "cd e", "", "\"x"]);
        assert_eq!(split_args(r"C:\dossier\x.txt"), [r"C:\dossier\x.txt"]);
        assert!(split_args("  ").is_empty());
    }

    #[test]
    fn utf8_in_pieces() {
        let mut u = Utf8Chunks::default();
        let text = "é€😀 fin";
        let out: String = text.bytes().map(|b| u.push(&[b])).collect();
        assert_eq!(out + &u.end(), text);
        assert_eq!(u.push(b"a\xe9b"), "a\u{fffd}b"); // Latin-1 : rien n'est bloqué
        assert_eq!(u.push(b"x\xc3"), "x");
        assert_eq!(u.end(), "\u{fffd}");
    }

    #[test]
    fn java_package_with_comment() {
        let f = std::env::temp_dir().join(format!("sc-pkg-{}.java", std::process::id()));
        std::fs::write(&f, "package fr.lab; // le TP\nclass A {}\n").unwrap();
        assert_eq!(java_package(&f), "fr.lab.");
        let _ = std::fs::remove_file(f);
    }

    /// Toute la sortie arrive avant la fin, et une boucle sans fin ne remplit pas la mémoire.
    #[cfg(unix)]
    #[test]
    fn output_then_exit_and_kill() {
        let ctx = eframe::egui::Context::default();
        let mut r = spawn(shell("seq 1 200000; exit 3", Path::new("/")), &ctx).unwrap();
        let (mut out, t) = (String::new(), Instant::now());
        let code = loop {
            if let Some(c) = r.poll_exit() { break c; }
            while let Some(Out::Stdout(s) | Out::Stderr(s)) = r.try_recv() { out.push_str(&s); }
            assert!(t.elapsed().as_secs() < 20);
        };
        assert_eq!(code, Some(3));
        assert!(out.ends_with("199999\n200000\n") && out.lines().count() == 200000);
        let mut r = spawn(shell("yes", Path::new("/")), &ctx).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let mut n = 0;
        while r.try_recv().is_some() && n < 1000 { n += 1; std::thread::sleep(Duration::from_micros(10)); }
        let pid = r.child.id();
        r.kill();
        assert!(!Path::new(&format!("/proc/{pid}")).exists(), "processus zombie");
    }
}
