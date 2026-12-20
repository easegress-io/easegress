// Copyright The Easegress Authors
// SPDX-License-Identifier: Apache-2.0

use anyhow::{Context, Result, ensure};
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;

pub fn configure(runtime: &eg_gateway::Runtime) -> Result<()> {
    let helper = std::env::current_exe()?.with_file_name(if cfg!(windows) {
        "eg-tun.exe"
    } else {
        "eg-tun"
    });
    if helper.is_file() {
        let helper = helper.canonicalize()?;
        runtime
            .desktop_tun
            .set(eg_gateway::desktop_tun::DesktopTun::new(move |args| {
                launch(&helper, &args)
            }))
            .map_err(|_| anyhow::anyhow!("desktop TUN already initialized"))?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn launch(helper: &Path, args: &[String]) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    for path in helper.ancestors() {
        let metadata = path.metadata()?;
        ensure!(
            metadata.uid() == 0 && metadata.mode() & 0o022 == 0,
            "install Easegress with the Debian package before starting TUN"
        );
    }
    let mut child = std::process::Command::new("/usr/bin/pkexec")
        .arg("--disable-internal-agent")
        .arg(helper)
        .args(args)
        .current_dir("/")
        .stdin(std::process::Stdio::null())
        .spawn()
        .context("start the PolicyKit administrator prompt")?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(windows)]
fn launch(helper: &Path, args: &[String]) -> Result<()> {
    use std::{
        os::windows::ffi::OsStrExt,
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::{
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
        UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath, ShellExecuteW},
    };
    let mut folder = null_mut();
    let result =
        unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, null_mut(), &mut folder) };
    ensure!(
        result >= 0 && !folder.is_null(),
        "could not locate Program Files"
    );
    let mut length = 0;
    while unsafe { *folder.add(length) } != 0 {
        length += 1;
    }
    use std::os::windows::ffi::OsStringExt;
    let program_files = PathBuf::from(std::ffi::OsString::from_wide(unsafe {
        std::slice::from_raw_parts(folder, length)
    }));
    unsafe { CoTaskMemFree(folder.cast()) };
    ensure!(
        helper.starts_with(program_files.canonicalize()?),
        "install Easegress in Program Files before starting TUN"
    );

    // Each parameter comes from fixed switches, a parsed CIDR, a socket address or a UUID.
    ensure!(
        args.iter().all(|arg| arg
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-:/.[]".contains(&c))),
        "invalid TUN argument"
    );
    let wide = |value: &std::ffi::OsStr| value.encode_wide().chain([0]).collect::<Vec<_>>();
    let operation = wide("runas".as_ref());
    let executable = wide(helper.as_os_str());
    let parameters = wide(args.join(" ").as_ref());
    let directory = wide(
        helper
            .parent()
            .context("TUN installation path missing")?
            .as_os_str(),
    );
    let initialized = unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) } >= 0;
    let result = unsafe {
        ShellExecuteW(
            null_mut(),
            operation.as_ptr(),
            executable.as_ptr(),
            parameters.as_ptr(),
            directory.as_ptr(),
            0,
        )
    } as usize;
    if initialized {
        unsafe { CoUninitialize() }
    };
    ensure!(
        result > 32,
        "Windows administrator launch failed ({result})"
    );
    Ok(())
}
