use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/rust-screen.ico");
    println!("cargo:rerun-if-env-changed=WINDRES");
    println!("cargo:rerun-if-env-changed=RC");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
    let msvc = env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    let output = if msvc { "app.res" } else { "app.o" };
    // windres cannot open a path with characters outside ASCII in every environment, so it
    // runs inside OUT_DIR and only sees relative names.
    for file in ["app.rc", "rust-screen.ico"] {
        fs::copy(PathBuf::from("assets").join(file), out_dir.join(file))
            .expect("the resource files can be copied to OUT_DIR");
    }
    let version = |part: &str| {
        env::var(format!("CARGO_PKG_VERSION{part}")).expect("Cargo sets the package version")
    };
    // VS_FF_PRERELEASE marks versions such as 0.11.0-beta.
    let flags = if version("_PRE").is_empty() { 0 } else { 2 };
    let defines = [
        format!("VERSION_MAJOR={}", version("_MAJOR")),
        format!("VERSION_MINOR={}", version("_MINOR")),
        format!("VERSION_PATCH={}", version("_PATCH")),
        format!("VERSION_TEXT={}", version("")),
        format!("VERSION_FLAGS={flags}"),
    ];
    let compiler = |program: std::ffi::OsString| {
        let mut command = Command::new(program);
        for define in &defines {
            command.args([if msvc { "/d" } else { "--define" }, define]);
        }
        if msvc {
            command.args(["/nologo", "/fo", output, "app.rc"]);
        } else {
            command.args(["--input", "app.rc", "--output-format=coff"]);
            command.args(["--output", output]);
        }
        command.current_dir(&out_dir);
        command
    };
    let configured = env::var_os(if msvc { "RC" } else { "WINDRES" });
    let program = configured
        .clone()
        .unwrap_or_else(|| if msvc { "rc.exe" } else { "windres.exe" }.into());
    let mut status = compiler(program).status();
    // IDEs and plain `cargo check` often run without run.ps1's MinGW PATH. Fall back
    // to the default MSYS2 location; windres also needs that directory's gcc on PATH
    // to preprocess the .rc file.
    if !msvc
        && configured.is_none()
        && status
            .as_ref()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        let directory = PathBuf::from(r"C:\msys64\mingw64\bin");
        let fallback = directory.join("windres.exe");
        if fallback.is_file() {
            let path = env::join_paths(
                std::iter::once(directory)
                    .chain(env::var_os("PATH").iter().flat_map(env::split_paths)),
            )
            .expect("PATH entries are valid");
            status = compiler(fallback.into_os_string())
                .env("PATH", path)
                .status();
        }
    }
    let status = status.expect(
        "Windows resource compilation requires windres (GNU, e.g. MSYS2 MinGW-w64) or rc.exe \
         (Windows SDK) on PATH, or the WINDRES / RC environment variable",
    );
    assert!(status.success(), "Windows resource compilation failed");
    println!(
        "cargo:rustc-link-arg-bins={}",
        out_dir.join(output).display()
    );
}
