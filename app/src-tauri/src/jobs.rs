//! Trabalhos longos com a saída ao vivo na interface: pacman, ajustes de sistema, etc. Com `root`, rodam
//! via `pkexec` (janela de senha do sistema). A interface recebe os eventos "job-log" (uma linha) e
//! "job-done" ({ok, message}); `app/ui/js/pkgjob.js` cuida disso.
//!
//! Quem chama monta o comando a partir de valores validados: nunca repassa texto livre da interface.

use reset_core::{packages, util};
use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager};

/// Um trabalho por vez (dois pacman/pkexec juntos só dariam erro de trava).
pub struct JobLock(pub Mutex<bool>);

#[derive(Clone, Serialize)]
struct JobDone {
    ok: bool,
    message: String,
}

/// Saída da tarefa: vai para a interface, para o arquivo de registro (que sobrevive ao fechar o app) e para a
/// memória, de onde sai o motivo da falha.
struct Output {
    app: AppHandle,
    lines: Vec<String>,
    file: Option<File>,
}

impl Output {
    fn line(&mut self, line: String) {
        self.to_file(&line);
        let _ = self.app.emit("job-log", &line);
        self.lines.push(line);
    }

    fn to_file(&mut self, line: &str) {
        if let Some(f) = &mut self.file {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// Abre o registro para acrescentar; recomeça quando passa de 1 MB. Sem registro, a tarefa roda do mesmo jeito.
fn open_log() -> Option<File> {
    let path = util::jobs_log_path()?;
    fs::create_dir_all(path.parent()?).ok()?;
    let big = fs::metadata(&path).is_ok_and(|m| m.len() > 1024 * 1024);
    if big {
        fs::remove_file(&path).ok()?;
    }
    OpenOptions::new().create(true).append(true).open(path).ok()
}

/// Roda `program args...` (caminho absoluto), com root se `root`, mandando cada linha para a interface.
/// Volta assim que o processo começa; o fim chega pelo evento "job-done".
pub fn spawn(app: &AppHandle, root: bool, program: &str, args: &[String]) -> Result<(), String> {
    let name = program.rsplit('/').next().unwrap_or(program);
    spawn_as(app, root, program, args, &format!("{name} {}", args.join(" ")))
}

/// Como `spawn`, mas mostrando `label` no registro em vez da linha de comando.
pub fn spawn_as(app: &AppHandle, root: bool, program: &str, args: &[String], label: &str) -> Result<(), String> {
    let lock = app.state::<JobLock>();
    {
        let mut running = lock.0.lock().unwrap();
        if *running {
            return Err("já tem uma tarefa em andamento. Espere ela terminar.".into());
        }
        *running = true;
    }
    let mut cmd = if root {
        let mut c = Command::new("pkexec");
        c.arg(program);
        c
    } else {
        Command::new(program)
    };
    let child = cmd.args(args).env("LC_ALL", "C").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            *lock.0.lock().unwrap() = false;
            return Err(if root { format!("não deu para pedir permissão de administrador (pkexec): {e}") } else { format!("não deu para rodar {program}: {e}") });
        }
    };
    let output = Arc::new(Mutex::new(Output { app: app.clone(), lines: Vec::new(), file: open_log() }));
    let now = Command::new("date").arg("+%F %T").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    output.lock().unwrap().to_file(&format!("\n=== {}", now.unwrap_or_default()));
    output.lock().unwrap().line(format!("$ {label}"));
    let pipe = |r: Box<dyn Read + Send>| {
        let output = output.clone();
        std::thread::spawn(move || {
            let mut r = BufReader::new(r);
            let mut buf = Vec::new();
            while r.read_until(b'\n', &mut buf).map(|n| n > 0).unwrap_or(false) {
                let line = String::from_utf8_lossy(&buf).trim_end().to_string();
                if !line.is_empty() {
                    output.lock().unwrap().line(line);
                }
                buf.clear();
            }
        })
    };
    let out = pipe(Box::new(child.stdout.take().unwrap()));
    let err = pipe(Box::new(child.stderr.take().unwrap()));
    let app = app.clone();
    std::thread::spawn(move || {
        let status = child.wait();
        let _ = (out.join(), err.join());
        let code = status.ok().and_then(|s| s.code());
        let (ok, message) = match code {
            Some(0) => (true, "Concluído.".to_string()),
            Some(126) if root => (false, "Cancelado: a senha não foi confirmada.".to_string()),
            Some(127) if root => (false, "Sem permissão de administrador para esta ação.".to_string()),
            Some(c) => {
                let why = packages::explain_failure(&output.lock().unwrap().lines).map(String::from);
                let saved = util::jobs_log_path().map(|p| format!(" Registro salvo em {}.", p.display())).unwrap_or_default();
                (false, format!("{}{saved}", why.unwrap_or_else(|| format!("Terminou com erro (código {c}). Veja o registro acima."))))
            }
            None => (false, "O processo foi interrompido.".to_string()),
        };
        output.lock().unwrap().to_file(&format!("--- {message}"));
        *app.state::<JobLock>().0.lock().unwrap() = false;
        let _ = app.emit("job-done", JobDone { ok, message });
    });
    Ok(())
}
