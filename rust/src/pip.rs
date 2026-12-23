//! Bibliothèques Python (module PyScripter) : liste, installation, suppression avec pip.
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver};

pub const SUGGESTED: &[(&str, &str)] = &[
    ("numpy", "calcul numérique, tableaux"),
    ("matplotlib", "graphiques"),
    ("pandas", "tableaux de données"),
    ("scikit-learn", "apprentissage automatique (SVM…)"),
    ("scipy", "maths scientifiques"),
    ("pygame-ce", "jeux 2D"),
    ("requests", "requêtes web"),
    ("pillow", "images"),
    ("sympy", "calcul formel"),
    ("pytest", "tests"),
    ("flask", "petits sites web"),
    ("pycryptodome", "chiffrement"),
];

pub enum Msg {
    Line(String),
    Listed(Vec<(String, String)>),
    Done(bool),
}

fn pip_cmd(py: &[String], args: &[&str]) -> Command {
    let mut c = Command::new(&py[0]);
    c.args(&py[1..]).args(["-m", "pip", "--disable-pip-version-check"]).args(args);
    c.env("PYTHONIOENCODING", "utf-8");
    #[cfg(windows)]
    { use std::os::windows::process::CommandExt; c.creation_flags(0x0800_0000); }
    c
}

pub fn list(py: Vec<String>, ctx: &eframe::egui::Context) -> Receiver<Msg> {
    let (tx, rx) = channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        // commande Python vide : pip_cmd indexerait py[0] et paniquerait
        if py.is_empty() { let _ = tx.send(Msg::Listed(Vec::new())); return; }
        let out = pip_cmd(&py, &["list", "--format=json"]).output();
        if let Ok(o) = &out {
            // pip absent, par exemple : le dire au lieu d'afficher une liste vide
            if !o.status.success() { let _ = tx.send(Msg::Line(String::from_utf8_lossy(&o.stderr).to_string())); }
        }
        let pkgs = out.ok().and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
            .and_then(|v| v.as_array().cloned()).unwrap_or_default().iter()
            .map(|p| (p["name"].as_str().unwrap_or("").to_string(), p["version"].as_str().unwrap_or("").to_string()))
            .collect::<Vec<_>>();
        let _ = tx.send(Msg::Listed(pkgs));
        ctx.request_repaint();
    });
    rx
}

/// Options à ajouter pour ce Python : aucune dans un environnement virtuel ; « --user » si ses
/// bibliothèques sont en lecture seule ; « --break-system-packages » seulement s'il le demande
/// (Ubuntu récent : les anciens pip ne connaissent pas cette option).
fn extra_args(py: &[String], install: bool) -> Vec<&'static str> {
    if !cfg!(unix) { return Vec::new(); }
    let code = "import os,sys,sysconfig as s\nv=sys.prefix!=sys.base_prefix\nprint(int(not v and not os.access(s.get_path('purelib'),os.W_OK)),int(not v and os.path.exists(os.path.join(s.get_path('stdlib'),'EXTERNALLY-MANAGED'))))";
    let out = Command::new(&py[0]).args(&py[1..]).args(["-c", code]).output().map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
    let f: Vec<&str> = out.split_whitespace().collect();
    let mut v = Vec::new();
    if install && f.first() == Some(&"1") { v.push("--user"); }
    if f.get(1) == Some(&"1") { v.push("--break-system-packages"); }
    v
}

/// install / uninstall ; sous Linux avec un Python du système, pip refuse sans --user
/// (et --break-system-packages sur Ubuntu récent) : on ajoute ce qu'il faut.
pub fn run(py: Vec<String>, install: bool, names: Vec<String>, ctx: &eframe::egui::Context) -> Receiver<Msg> {
    let (tx, rx) = channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        // commande Python vide : pip_cmd indexerait py[0] et paniquerait
        if py.is_empty() {
            let _ = tx.send(Msg::Line("Python est introuvable : pip ne peut pas être lancé.\n".into()));
            let _ = tx.send(Msg::Done(false));
            ctx.request_repaint();
            return;
        }
        let mut args: Vec<String> = if install { vec!["install".into(), "--upgrade".into()] } else { vec!["uninstall".into(), "-y".into()] };
        args.extend(extra_args(&py, install).into_iter().map(String::from));
        args.extend(names);
        let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let _ = tx.send(Msg::Line(format!("$ pip {}\n", refs.join(" "))));
        let child = pip_cmd(&py, &refs).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
        let ok = match child {
            Ok(mut c) => {
                use std::io::{BufRead, BufReader};
                let mut err_thread: Option<std::thread::JoinHandle<()>> = None;
                if let Some(err) = c.stderr.take() {
                    let tx2 = tx.clone();
                    let ctx2 = ctx.clone();
                    err_thread = Some(std::thread::spawn(move || for l in BufReader::new(err).lines().map_while(Result::ok) {
                        let _ = tx2.send(Msg::Line(format!("{l}\n"))); ctx2.request_repaint(); }));
                }
                if let Some(out) = c.stdout.take() {
                    for l in BufReader::new(out).lines().map_while(Result::ok) {
                        let _ = tx.send(Msg::Line(format!("{l}\n")));
                        ctx.request_repaint();
                    }
                }
                if let Some(h) = err_thread { let _ = h.join(); }
                c.wait().map(|s| s.success()).unwrap_or(false)
            }
            Err(e) => { let _ = tx.send(Msg::Line(format!("pip impossible : {e}\n"))); false }
        };
        let _ = tx.send(Msg::Done(ok));
        ctx.request_repaint();
    });
    rx
}
