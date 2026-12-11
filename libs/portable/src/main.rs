#![windows_subsystem = "windows"]

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use bin_reader::{normalize_path, BinaryReader};

pub mod bin_reader;
#[cfg(windows)]
mod ui;

#[cfg(windows)]
const APP_METADATA: &[u8] = include_bytes!("../app_metadata.toml");
#[cfg(not(windows))]
const APP_METADATA: &[u8] = &[];
const APP_METADATA_CONFIG: &str = "meta.toml";
const META_LINE_PREFIX_TIMESTAMP: &str = "timestamp = ";
const META_LINE_PREFIX_FILE: &str = "file = ";
const APP_PREFIX: &str = "rustdesk";
#[cfg(windows)]
const VERIFIED_UPDATE_FILE_PREFIX: &str = "rustdesk-verified-";
const APPNAME_RUNTIME_ENV_KEY: &str = "RUSTDESK_APPNAME";
// JrTechDesk: caminho completo deste .exe, para o app portátil (suporte) se trocar
// pela versão nova ao atualizar. Manter igual em src/platform/windows/verified_update.rs.
const JRTECH_PORTABLE_EXE_ENV_KEY: &str = "JRTECH_PORTABLE_EXE";
// JrTechDesk: PID da versão antiga, que ainda está fechando quando a nova é aberta.
#[cfg(windows)]
const JRTECH_UPDATE_WAIT_PID_ENV_KEY: &str = "JRTECH_UPDATE_WAIT_PID";
#[cfg(windows)]
const SET_FOREGROUND_WINDOW_ENV_KEY: &str = "SET_FOREGROUND_WINDOW";

// Keep in sync with kJrTechStartupFailure in flutter/windows/runner/main.cpp.
#[cfg(any(windows, test))]
const JRTECH_STARTUP_FAILURE: u32 = 0x5253_000D;

#[cfg(any(windows, test))]
fn startup_exit_requires_rollback(code: u32) -> bool {
    matches!(
        code,
        JRTECH_STARTUP_FAILURE
            | 0xC000_0005 // STATUS_ACCESS_VIOLATION
            | 0xC000_001D // STATUS_ILLEGAL_INSTRUCTION
            | 0xC000_007B // STATUS_INVALID_IMAGE_FORMAT
            | 0xC000_0094 // STATUS_INTEGER_DIVIDE_BY_ZERO
            | 0xC000_00FD // STATUS_STACK_OVERFLOW
            | 0xC000_0135 // STATUS_DLL_NOT_FOUND
            | 0xC000_0139 // STATUS_ENTRYPOINT_NOT_FOUND
            | 0xC000_0142 // STATUS_DLL_INIT_FAILED
            | 0xC000_0409 // STATUS_STACK_BUFFER_OVERRUN
            | 0xC000_0602 // STATUS_FAIL_FAST_EXCEPTION
    )
}

// The extraction directory follows whatever executable the payload asks for, so a
// custom client gets its own directory instead of sharing RustDesk's. Falls back to
// APP_PREFIX when no package is injected, which keeps stock builds unchanged.
fn app_dir_name(exe: &str) -> String {
    Path::new(&exe.replace('\\', "/"))
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(|stem| stem.trim().to_lowercase())
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| APP_PREFIX.to_owned())
}

fn is_timestamp_matches(dir: &Path, ts: &mut u64) -> bool {
    let Ok(app_metadata) = std::str::from_utf8(APP_METADATA) else {
        return true;
    };
    for line in app_metadata.lines() {
        if line.starts_with(META_LINE_PREFIX_TIMESTAMP) {
            if let Ok(stored_ts) = line.replace(META_LINE_PREFIX_TIMESTAMP, "").parse::<u64>() {
                *ts = stored_ts;
                break;
            }
        }
    }
    if *ts == 0 {
        return true;
    }

    if let Ok(content) = std::fs::read_to_string(dir.join(APP_METADATA_CONFIG)) {
        for line in content.lines() {
            if line.starts_with(META_LINE_PREFIX_TIMESTAMP) {
                if let Ok(stored_ts) = line.replace(META_LINE_PREFIX_TIMESTAMP, "").parse::<u64>() {
                    return *ts == stored_ts;
                }
            }
        }
    }
    false
}

fn write_meta(dir: &Path, ts: u64, package_paths: &[String]) {
    let meta_file = dir.join(APP_METADATA_CONFIG);
    let mut content = format!("{}{}\n", META_LINE_PREFIX_TIMESTAMP, ts);
    for path in package_paths {
        content.push_str(&format!("{}{}\n", META_LINE_PREFIX_FILE, path));
    }
    // Ignore is ok here
    let _ = std::fs::write(meta_file, content);
}

fn previous_package_files(dir: &Path) -> Vec<String> {
    let Ok(content) = std::fs::read_to_string(dir.join(APP_METADATA_CONFIG)) else {
        return Vec::new();
    };
    content
        .lines()
        .filter_map(|line| line.strip_prefix(META_LINE_PREFIX_FILE))
        .map(|path| path.trim().to_owned())
        .collect()
}

// meta.toml is plain text in a user-writable directory, and it now drives deletion,
// so the path is rebuilt from plain components rather than joined as written. A
// prefix, root or parent component would otherwise escape the extraction directory:
// Path::join replaces the base entirely when given an absolute path.
fn resolve_within(dir: &Path, relative: &str) -> Option<PathBuf> {
    use std::path::Component;
    let mut path = dir.to_path_buf();
    let mut any = false;
    for component in Path::new(&relative.replace('\\', "/")).components() {
        match component {
            Component::Normal(part) => {
                // A drive-relative name like "C:x" parses as Normal, and only a
                // Windows host would classify "C:/..." as a Prefix, so the colon is
                // rejected outright rather than relying on the host's parser.
                if part.to_string_lossy().contains(':') {
                    return None;
                }
                path.push(part);
                any = true;
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    if any {
        Some(path)
    } else {
        None
    }
}

// A customer who drops a branding asset gets a package without it, and the file
// would otherwise linger in an existing extraction and keep being used. The wipe
// cannot cover this: it is keyed on the packer's build timestamp, which is now the
// same for every customer of a release.
fn remove_dropped_package_files_with<F>(
    dir: &Path,
    current: &[String],
    mut remove_file: F,
) -> Vec<String>
where
    F: FnMut(&Path) -> std::io::Result<()>,
{
    let keep: std::collections::HashSet<String> =
        current.iter().map(|p| normalize_path(p)).collect();
    let mut failed = Vec::new();
    for previous in previous_package_files(dir) {
        if keep.contains(&normalize_path(&previous)) {
            continue;
        }
        let Some(path) = resolve_within(dir, &previous) else {
            continue;
        };
        if path.is_file() {
            println!("removing dropped {}", previous);
            if let Err(error) = remove_file(&path) {
                eprintln!("failed to remove dropped {}: {}", previous, error);
                failed.push(previous);
            }
        }
    }
    failed
}

fn remove_dropped_package_files(dir: &Path, current: &[String]) -> Vec<String> {
    remove_dropped_package_files_with(dir, current, |path| std::fs::remove_file(path))
}

fn setup(
    reader: BinaryReader,
    dir: Option<PathBuf>,
    clear: bool,
    _args: &Vec<String>,
    _ui: &mut bool,
) -> Option<PathBuf> {
    let dir = if let Some(dir) = dir {
        dir
    } else {
        // home dir
        if let Some(dir) = dirs::data_local_dir() {
            dir.join(app_dir_name(&reader.exe))
        } else {
            eprintln!("not found data local dir");
            return None;
        }
    };

    let mut ts = 0;
    if clear || !is_timestamp_matches(&dir, &mut ts) {
        #[cfg(windows)]
        if _args.is_empty() {
            *_ui = true;
            ui::setup();
        }
        std::fs::remove_dir_all(&dir).ok();
    }
    let mut metadata_paths = reader.package_paths.clone();
    metadata_paths.extend(remove_dropped_package_files(&dir, &reader.package_paths));
    for file in reader.files.iter() {
        if let Err(e) = file.write_to_file(&dir) {
            // Extração incompleta: não abre um app com arquivos misturados.
            eprintln!("failed to extract into {}: {}", dir.display(), e);
            return None;
        }
    }
    write_meta(&dir, ts, &metadata_paths);
    #[cfg(windows)]
    win::copy_runtime_broker(&dir);
    #[cfg(linux)]
    reader.configure_permission(&dir);
    Some(dir.join(&reader.exe))
}

fn use_null_stdio() -> bool {
    #[cfg(windows)]
    {
        // When running in CMD on Windows 7, using Stdio::inherit() with spawn returns an "invalid handle" error.
        // Since using Stdio::null() didn’t cause any issues, and determining whether the program is launched from CMD or by double-clicking would require calling more APIs during startup, we also use Stdio::null() when launched by double-clicking on Windows 7.
        let is_windows_7 = is_windows_7();
        println!("is windows7: {}", is_windows_7);
        return is_windows_7;
    }
    #[cfg(not(windows))]
    false
}

#[cfg(windows)]
fn is_windows_7() -> bool {
    use windows::Wdk::System::SystemServices::RtlGetVersion;
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;

    unsafe {
        let mut version_info = OSVERSIONINFOW::default();
        version_info.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOW>() as u32;

        if RtlGetVersion(&mut version_info).is_ok() {
            // Windows 7 is version 6.1
            println!(
                "Windows version: {}.{}",
                version_info.dwMajorVersion, version_info.dwMinorVersion
            );
            return version_info.dwMajorVersion == 6 && version_info.dwMinorVersion == 1;
        }
    }
    false
}

fn execute(path: PathBuf, args: Vec<String>, _ui: bool) -> Option<std::process::Child> {
    println!("executing {}", path.display());
    // setup env
    let exe = std::env::current_exe().unwrap_or_default();
    let exe_name = exe.file_name().unwrap_or_default();
    // run executable
    let mut cmd = Command::new(path);
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(winapi::um::winbase::CREATE_NO_WINDOW);
        if _ui {
            cmd.env(SET_FOREGROUND_WINDOW_ENV_KEY, "1");
        }
    }

    cmd.env(APPNAME_RUNTIME_ENV_KEY, exe_name);
    cmd.env(JRTECH_PORTABLE_EXE_ENV_KEY, &exe);
    #[cfg(windows)]
    cmd.env_remove(JRTECH_UPDATE_WAIT_PID_ENV_KEY);
    if use_null_stdio() {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    } else {
        cmd.stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
    }
    let _child = cmd.spawn();

    #[cfg(windows)]
    if _ui {
        match &_child {
            Ok(child) => unsafe {
                winapi::um::winuser::AllowSetForegroundWindow(child.id() as u32);
            },
            Err(e) => {
                eprintln!("{:?}", e);
            }
        }
    }
    _child.ok()
}

fn main() -> Result<(), String> {
    let mut args = Vec::new();
    let mut arg_exe = Default::default();
    let mut i = 0;
    for arg in std::env::args() {
        if i == 0 {
            arg_exe = arg.clone();
        } else {
            args.push(arg);
        }
        i += 1;
    }
    let click_setup = args.is_empty() && arg_exe.to_lowercase().ends_with("install.exe");
    #[cfg(windows)]
    let quick_support = args.is_empty() && win::is_quick_support_exe(&arg_exe);
    #[cfg(not(windows))]
    let quick_support = false;

    #[cfg(windows)]
    if args.first().is_some_and(|arg| arg == "--update") {
        if let Err(err) = win::schedule_verified_update_cleanup() {
            eprintln!("Failed to schedule verified update file cleanup: {}", err);
        }
    }

    let mut ui = false;
    // JrTechDesk: aberto pela versão antiga depois de ela trocar o .exe (ver
    // src/platform/windows/verified_update.rs). Se ler o pacote, extrair ou abrir o app
    // falhar, a cópia anterior (.old) volta para o lugar. Ela só é apagada se o app ainda
    // estiver rodando depois de alguns segundos. Uma falha conhecida nesse intervalo restaura.
    #[cfg(windows)]
    let updating = std::env::var_os(JRTECH_UPDATE_WAIT_PID_ENV_KEY).is_some();
    #[cfg(windows)]
    let silent = args.contains(&"--silent-install".to_owned());
    let reader = match BinaryReader::new() {
        Ok(reader) => reader,
        Err(e) => {
            #[cfg(windows)]
            if updating && win::restore_previous_copy(true) {
                std::process::exit(1);
            } else if !silent {
                win::show_error("O JrTechDesk não conseguiu ler o próprio pacote.\n\nBaixe o JrTechDesk de novo pelo site oficial.");
            }
            return Err(e);
        }
    };
    // JrTechDesk: aberto pela versão antiga depois de se atualizar. Espera ela fechar
    // antes de extrair, senão os arquivos dela ainda estão em uso.
    #[cfg(windows)]
    if let Some(dir) = dirs::data_local_dir() {
        if !win::wait_for_previous_instance(&dir.join(app_dir_name(&reader.exe)).join(&reader.exe)) {
            // Extrair agora abriria a versão antiga ou uma mistura das duas. Põe a versão
            // anterior de volta no lugar (sem abrir: ela ainda está rodando); a atualização
            // pode ser feita de novo depois.
            if win::restore_previous_copy(false) {
                win::show_error("A versão anterior do JrTechDesk ainda estava aberta, então a atualização não foi feita e a versão anterior foi mantida.\n\nFeche o JrTechDesk e atualize de novo.");
            } else {
                win::show_error("A versão anterior do JrTechDesk ainda está aberta e a atualização não pôde terminar.\n\nFeche o JrTechDesk e abra este arquivo de novo.");
            }
            std::process::exit(1);
        }
    }
    let setup_result = setup(
        reader,
        None,
        click_setup || args.contains(&"--silent-install".to_owned()),
        &args,
        &mut ui,
    );
    let extracted = setup_result.is_some();
    let child = if let Some(exe) = setup_result {
        if click_setup {
            args = vec!["--install".to_owned()];
        } else if quick_support {
            args = vec!["--quick_support".to_owned()];
        }
        execute(exe, args, ui)
    } else {
        None
    };
    #[cfg(windows)]
    if updating {
        match child {
            Some(child) => match win::check_startup(child) {
                Ok(None) => win::remove_previous_copy(),
                Ok(Some(status))
                    if status
                        .code()
                        .is_some_and(|code| startup_exit_requires_rollback(code as u32)) =>
                {
                    win::recover_failed_update();
                }
                // O runner também pode sair com código genérico quando outra janela já está
                // aberta. Nesses casos ou se o estado for desconhecido, preserva o .old.
                Ok(Some(_)) | Err(_) => {}
            },
            None => win::recover_failed_update(),
        }
    } else if !extracted {
        if !silent {
            win::show_error("O JrTechDesk não conseguiu preparar os próprios arquivos.\n\nFeche o JrTechDesk que estiver aberto e abra este arquivo de novo.");
        }
        std::process::exit(1);
    } else if let Some(child) = child {
        // Abriu normalmente e continua rodando: sobras de uma atualização anterior podem sair.
        // Só depois da mesma espera da atualização, para não perder a cópia anterior se esta
        // versão cair logo ao abrir.
        if win::has_previous_copy() && matches!(win::check_startup(child), Ok(None)) {
            win::remove_previous_copy();
        }
    }
    #[cfg(not(windows))]
    let _ = (extracted, child);
    Ok(())
}

#[cfg(windows)]
mod win {
    use std::{fs, os::windows::process::CommandExt, path::Path, process::Command};

    // Used for privacy mode(magnifier impl).
    pub const RUNTIME_BROKER_EXE: &'static str = "C:\\Windows\\System32\\RuntimeBroker.exe";
    pub const WIN_TOPMOST_INJECTED_PROCESS_EXE: &'static str = "RuntimeBroker_rustdesk.exe";

    pub(super) fn schedule_verified_update_cleanup() -> std::io::Result<()> {
        use windows::{
            core::{HSTRING, PCWSTR},
            Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT},
        };

        let current_exe = std::env::current_exe()?;
        let is_verified_update = current_exe
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.starts_with(super::VERIFIED_UPDATE_FILE_PREFIX) && name.ends_with(".exe")
            });
        if !is_verified_update {
            return Ok(());
        }

        unsafe {
            MoveFileExW(
                &HSTRING::from(current_exe.as_path()),
                PCWSTR::null(),
                MOVEFILE_DELAY_UNTIL_REBOOT,
            )
        }
        .map_err(std::io::Error::other)
    }

    /// `extracted_exe`: o app extraído pela versão antiga, que o `--cm` dela pode segurar
    /// por alguns segundos depois de o processo principal fechar.
    /// Retorna `false` se a versão antiga não soltou os arquivos a tempo.
    pub(super) fn wait_for_previous_instance(extracted_exe: &Path) -> bool {
        let Some(pid) = std::env::var(super::JRTECH_UPDATE_WAIT_PID_ENV_KEY)
            .ok()
            .and_then(|pid| pid.parse::<u32>().ok())
        else {
            return true;
        };
        unsafe {
            use winapi::um::{
                handleapi::CloseHandle, processthreadsapi::OpenProcess,
                synchapi::WaitForSingleObject, winbase::WAIT_OBJECT_0, winnt::SYNCHRONIZE,
            };
            let process = OpenProcess(SYNCHRONIZE, 0, pid);
            if process.is_null() {
                println!("previous instance {} already exited", pid);
            } else {
                let exited = WaitForSingleObject(process, 60_000) == WAIT_OBJECT_0;
                CloseHandle(process);
                if !exited {
                    eprintln!("previous instance {} did not exit in 60s", pid);
                    return false;
                }
            }
        }
        // Os outros processos da versão antiga (--cm, serviço portátil) ainda podem segurar
        // o exe extraído. Espera ele ficar livre para escrita, até 30 s.
        if extracted_exe.exists() {
            let start = std::time::Instant::now();
            while fs::OpenOptions::new().write(true).open(extracted_exe).is_err() {
                if start.elapsed() > std::time::Duration::from_secs(30) {
                    eprintln!("{} still in use after 30s", extracted_exe.display());
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
        true
    }

    fn sibling(exe: &Path, suffix: &str) -> std::path::PathBuf {
        let mut path = exe.as_os_str().to_owned();
        path.push(suffix);
        path.into()
    }

    /// Retorna o status de saída, ou None se o app continuar rodando após a espera.
    pub(super) fn check_startup(
        mut child: std::process::Child,
    ) -> std::io::Result<Option<std::process::ExitStatus>> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match child.try_wait() {
                Ok(None) if std::time::Instant::now() >= deadline => return Ok(None),
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(250)),
                Ok(Some(status)) => {
                    eprintln!("new version exited early: {}", status);
                    return Ok(Some(status));
                }
                Err(e) => {
                    eprintln!("failed to check the new version: {}", e);
                    return Err(e);
                }
            }
        }
    }

    pub(super) fn recover_failed_update() -> ! {
        if !restore_previous_copy(true) {
            show_error("A atualização do JrTechDesk falhou e a versão anterior não pôde ser restaurada.\n\nBaixe o JrTechDesk de novo pelo site oficial.");
        }
        std::process::exit(1);
    }

    pub(super) fn has_previous_copy() -> bool {
        std::env::current_exe().is_ok_and(|exe| {
            sibling(&exe, ".old").exists() || sibling(&exe, ".falhou").exists()
        })
    }

    /// A versão nova extraiu e abriu: a cópia anterior não é mais necessária.
    pub(super) fn remove_previous_copy() {
        if let Ok(exe) = std::env::current_exe() {
            for leftover in [sibling(&exe, ".old"), sibling(&exe, ".falhou")] {
                if leftover.exists() {
                    if let Err(e) = fs::remove_file(&leftover) {
                        eprintln!("failed to remove {}: {}", leftover.display(), e);
                    }
                }
            }
        }
    }

    /// A versão nova não conseguiu ler, extrair ou abrir: põe a anterior de volta no lugar
    /// e, com `start`, avisa e a abre. Retorna `false` se não havia cópia anterior ou a troca
    /// falhou.
    pub(super) fn restore_previous_copy(start: bool) -> bool {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let old = sibling(&exe, ".old");
        if !old.is_file() {
            return false;
        }
        // Um .exe em uso pode ser renomeado, não apagado.
        let failed = sibling(&exe, ".falhou");
        let _ = fs::remove_file(&failed);
        if let Err(e) = fs::rename(&exe, &failed) {
            eprintln!("failed to move {} aside: {}", exe.display(), e);
            return false;
        }
        if let Err(e) = fs::rename(&old, &exe) {
            eprintln!("failed to restore {}: {}", old.display(), e);
            let _ = fs::rename(&failed, &exe);
            return false;
        }
        if !start {
            return true;
        }
        show_error("A atualização do JrTechDesk não pôde terminar. A versão anterior foi restaurada e será aberta agora.");
        if let Err(e) = Command::new(&exe)
            .env_remove(super::JRTECH_UPDATE_WAIT_PID_ENV_KEY)
            .spawn()
        {
            eprintln!("failed to start the previous version: {}", e);
        }
        true
    }

    pub(super) fn show_error(text: &str) {
        use std::os::windows::ffi::OsStrExt;
        super::ui::close();
        let wide = |s: &str| {
            std::ffi::OsStr::new(s)
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<u16>>()
        };
        let (text, title) = (wide(text), wide("JrTechDesk"));
        unsafe {
            use winapi::um::winuser::{MessageBoxW, MB_ICONERROR, MB_OK};
            MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR);
        }
    }

    pub(super) fn copy_runtime_broker(dir: &Path) {
        let src = RUNTIME_BROKER_EXE;
        let tgt = WIN_TOPMOST_INJECTED_PROCESS_EXE;
        let target_file = dir.join(tgt);
        if target_file.exists() {
            if let (Ok(src_file), Ok(tgt_file)) = (fs::read(src), fs::read(&target_file)) {
                let src_md5 = format!("{:x}", md5::compute(&src_file));
                let tgt_md5 = format!("{:x}", md5::compute(&tgt_file));
                if src_md5 == tgt_md5 {
                    return;
                }
            }
        }
        let _allow_err = Command::new("taskkill")
            .args(&["/F", "/IM", "RuntimeBroker_rustdesk.exe"])
            .creation_flags(winapi::um::winbase::CREATE_NO_WINDOW)
            .output();
        let _allow_err = std::fs::copy(src, &format!("{}\\{}", dir.to_string_lossy(), tgt));
    }

    /// Check if the executable is a Quick Support version.
    /// Note: This function must be kept in sync with `src/core_main.rs`.
    #[inline]
    pub(super) fn is_quick_support_exe(exe: &str) -> bool {
        let exe = exe.to_lowercase();
        exe.contains("-qs-") || exe.contains("-qs.exe") || exe.contains("_qs.exe")
    }
}

#[cfg(test)]
mod meta_tests {
    use super::*;

    #[test]
    fn startup_exit_distinguishes_failure_from_normal_or_ambiguous_exit() {
        for code in [JRTECH_STARTUP_FAILURE, 0xC000_0005, 0xC000_0135, 0xC000_0409] {
            assert!(startup_exit_requires_rollback(code), "{code:#010x}");
        }
        for code in [0, 1, 1223, 0xC000_013A, 0x8007_04C7] {
            assert!(!startup_exit_requires_rollback(code), "{code:#010x}");
        }
    }

    #[test]
    fn resolve_within_rejects_paths_that_escape() {
        let base = Path::new("/base");
        assert_eq!(
            resolve_within(base, "./data/logo.png"),
            Some(base.join("data").join("logo.png"))
        );
        assert_eq!(
            resolve_within(base, ".\\data\\logo.png"),
            Some(base.join("data").join("logo.png"))
        );
        // meta.toml is user-writable, so these must not reach remove_file.
        assert_eq!(resolve_within(base, "../../etc/passwd"), None);
        assert_eq!(resolve_within(base, "/etc/passwd"), None);
        assert_eq!(resolve_within(base, "C:\\Windows\\System32\\x.dll"), None);
        assert_eq!(resolve_within(base, "."), None);
        assert_eq!(resolve_within(base, ""), None);
    }
}
