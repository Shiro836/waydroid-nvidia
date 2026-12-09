use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn run_cmd(cmd: &mut Command, label: &str) {
    let status = cmd
        .status()
        .unwrap_or_else(|e| panic!("failed to launch {label}: {e}"));
    assert!(status.success(), "{label} exited with {status}");
}

fn gen_protocol(xml: &str, name: &str, mode: &str, out_dir: &Path) -> PathBuf {
    let header = out_dir.join(format!("{name}-{mode}-protocol.h"));
    let code = out_dir.join(format!("{name}-protocol.c"));

    let header_kind = match mode {
        "client" => "client-header",
        "server" => "server-header",
        _ => panic!("unknown protocol mode {mode}"),
    };

    run_cmd(
        Command::new("wayland-scanner")
            .arg(header_kind)
            .arg(xml)
            .arg(&header),
        &format!("wayland-scanner {header_kind} {name}"),
    );

    if !code.exists() {
        run_cmd(
            Command::new("wayland-scanner")
                .arg("private-code")
                .arg(xml)
                .arg(&code),
            &format!("wayland-scanner private-code {name}"),
        );
    }

    code
}

fn compile_shader(src: &str, out_name: &str, out_dir: &Path) {
    println!("cargo:rerun-if-changed={src}");
    let out = out_dir.join(out_name);
    if Command::new("glslc").arg("--version").output().is_ok() {
        run_cmd(
            Command::new("glslc")
                .arg("-O")
                .arg("-fshader-stage=compute")
                .arg(src)
                .arg("-o")
                .arg(&out),
            &format!("glslc {src}"),
        );
    } else {
        run_cmd(
            Command::new("glslangValidator")
                .arg("-V")
                .arg("-S")
                .arg("comp")
                .arg(src)
                .arg("-o")
                .arg(&out),
            &format!("glslangValidator {src}"),
        );
    }
}

fn pick_protocol(proto_root: &str, candidates: &[&str]) -> String {
    for rel in candidates {
        let p = format!("{proto_root}/{rel}");
        if Path::new(&p).is_file() {
            return p;
        }
    }
    panic!("wayland-protocols XML not found under {proto_root}: {candidates:?}");
}

fn main() {
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let proto_root = "/usr/share/wayland-protocols";

    let xdg_xml = format!("{proto_root}/stable/xdg-shell/xdg-shell.xml");
    let pres_xml = format!("{proto_root}/stable/presentation-time/presentation-time.xml");
    let dmabuf_xml = pick_protocol(
        proto_root,
        &[
            "stable/linux-dmabuf/linux-dmabuf-v1.xml",
            "unstable/linux-dmabuf/linux-dmabuf-unstable-v1.xml",
        ],
    );
    let viewporter_xml = format!("{proto_root}/stable/viewporter/viewporter.xml");
    let explicit_sync_xml = format!(
        "{proto_root}/unstable/linux-explicit-synchronization/linux-explicit-synchronization-unstable-v1.xml"
    );

    let mut c_sources = Vec::new();
    // Client-side protocol headers & code
    c_sources.push(gen_protocol(&xdg_xml, "xdg-shell", "client", &out_dir));
    c_sources.push(gen_protocol(&pres_xml, "presentation-time", "client", &out_dir));
    c_sources.push(gen_protocol(&dmabuf_xml, "linux-dmabuf-v1", "client", &out_dir));
    c_sources.push(gen_protocol(
        &explicit_sync_xml,
        "linux-explicit-synchronization-unstable-v1",
        "client",
        &out_dir,
    ));

    // Server-side protocol headers & code (reuses generated private-code .c)
    let _ = gen_protocol(&xdg_xml, "xdg-shell", "server", &out_dir);
    let _ = gen_protocol(&pres_xml, "presentation-time", "server", &out_dir);
    let _ = gen_protocol(&dmabuf_xml, "linux-dmabuf-v1", "server", &out_dir);
    c_sources.push(gen_protocol(&viewporter_xml, "viewporter", "server", &out_dir));
    let _ = gen_protocol(
        &explicit_sync_xml,
        "linux-explicit-synchronization-unstable-v1",
        "server",
        &out_dir,
    );

    println!("cargo:rerun-if-changed=c/wl_client_glue.c");
    println!("cargo:rerun-if-changed=c/wl_server_glue.c");
    c_sources.push(PathBuf::from("c/wl_client_glue.c"));
    if Path::new("c/wl_server_glue.c").exists() {
        c_sources.push(PathBuf::from("c/wl_server_glue.c"));
    }

    let mut objects = Vec::new();
    for src in &c_sources {
        let stem = src
            .file_stem()
            .and_then(|s| s.to_str())
            .expect("invalid C filename");
        let obj = out_dir.join(format!("{stem}.o"));
        run_cmd(
            Command::new("gcc")
                .arg("-O2")
                .arg("-fPIC")
                .arg("-Wall")
                .arg("-Wextra")
                .arg("-Wno-unused-parameter")
                .arg("-I")
                .arg(&out_dir)
                .arg("-I")
                .arg("c")
                .arg("-c")
                .arg(src)
                .arg("-o")
                .arg(&obj),
            &format!("gcc {stem}"),
        );
        objects.push(obj);
    }

    let archive = out_dir.join("libwl_glue.a");
    let mut ar = Command::new("ar");
    ar.arg("rcs").arg(&archive);
    for obj in &objects {
        ar.arg(obj);
    }
    run_cmd(&mut ar, "ar libwl_glue.a");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=wl_glue");
    println!("cargo:rustc-link-lib=wayland-client");
    println!("cargo:rustc-link-lib=wayland-server");
    println!("cargo:rustc-link-lib=vulkan");

    compile_shader("shaders/test_pattern.comp", "test_pattern.spv", &out_dir);
    compile_shader("shaders/sgsr1.comp", "sgsr1.spv", &out_dir);
    compile_shader("shaders/of_interp.comp", "of_interp.spv", &out_dir);
    compile_shader("shaders/overlay_blend.comp", "overlay_blend.spv", &out_dir);
}
