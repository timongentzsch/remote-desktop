//! Builds x264 from the pinned sources in x264/ and links it statically, so the binary carries its encoder
//! instead of depending on whichever x264 version a distribution ships. Needs nasm when targeting x86.
//! The GPU encoders need only the headers in nv-codec-headers/ and libva/, and receiving the screen casts of
//! GNOME and KDE only those in pipewire/; the libraries of all three are loaded at run time.

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;

/// A command as one string of words, the form x264's configure script takes its tools in.
fn words(command: &Command) -> OsString {
    let mut joined = command.get_program().to_os_string();
    for argument in command.get_args() {
        joined.push(" ");
        joined.push(argument);
    }
    joined
}

/// The C sources: the encoders behind stream/encode.rs, of which VA-API's are built on Linux only, and on Linux
/// PipeWire's stream behind platform/linux/capture/pipewire.rs.
const ENCODERS: [&str; 3] = ["src/stream/x264.c", "src/stream/nvenc.c", "src/stream/nal.c"];
const VAAPI: [&str; 3] = ["src/stream/vaapi.c", "src/stream/vaapi_h264.c", "src/stream/vaapi_hevc.c"];
/// libva's headers, of which va/va_version.h is made from its template, with the version libva's build gives it.
const LIBVA: &str = "libva";
const PIPEWIRE: &str = "src/platform/linux/capture/pipewire_stream.c";
/// macOS's captions, screen capture, controls on the screen, sound, clipboard and virtual display, and the frameworks they use.
const OBJECTIVE_C: [&str; 7] = [
    "src/platform/macos/caption.m",
    "src/platform/macos/capture.m",
    "src/platform/macos/elements.m",
    "src/platform/macos/sound.m",
    "src/platform/macos/pasteboard.m",
    "src/platform/macos/virtual_screen.m",
    "src/stream/videotoolbox.m",
];
const FRAMEWORKS: [&str; 9] = [
    "ScreenCaptureKit",
    "CoreMedia",
    "CoreVideo",
    "Foundation",
    "ApplicationServices",
    "AppKit",
    "QuartzCore",
    "VideoToolbox",
    "Metal",
];

/// Makes va/va_version.h from libva's template and the VA-API version in its meson.build; returns the directory
/// to add to the include path for it.
fn libva_version() -> PathBuf {
    let meson = std::fs::read_to_string(format!("{LIBVA}/meson.build")).expect("libva/ is checked out");
    let number = |name: &str| {
        let line = meson.lines().find(|line| line.trim_start().starts_with(name)).expect("a VA-API version");
        line.split('=').nth(1).unwrap().trim().to_owned()
    };
    let (major, minor, micro) =
        (number("va_api_major_version"), number("va_api_minor_version"), number("va_api_micro_version"));
    let header = std::fs::read_to_string(format!("{LIBVA}/va/va_version.h.in"))
        .unwrap()
        .replace("@VA_API_MAJOR_VERSION@", &major)
        .replace("@VA_API_MINOR_VERSION@", &minor)
        .replace("@VA_API_MICRO_VERSION@", &micro)
        .replace("@VA_API_VERSION@", &format!("{major}.{minor}.{micro}"));
    let directory = PathBuf::from(env::var("OUT_DIR").unwrap()).join("libva");
    std::fs::create_dir_all(directory.join("va")).unwrap();
    std::fs::write(directory.join("va/va_version.h"), header).unwrap();
    directory
}

/// The system part of the target as x264's configure script takes it.
fn x264_system(system: &str) -> &'static str {
    match system {
        "macos" => "apple-darwin",
        "windows" => "w64-mingw32",
        _ => "linux",
    }
}

fn run(command: &mut Command) {
    let status = command.status().unwrap_or_else(|error| panic!("cannot run {command:?}: {error}"));
    assert!(status.success(), "{command:?} failed");
}

fn main() {
    let headers = [
        "src/stream/encoder.h",
        "src/stream/cqp.h",
        "src/stream/nal.h",
        "src/stream/vaapi.h",
        "src/platform/macos/recording.h",
    ];
    for file in ENCODERS.iter().chain(&VAAPI).chain(&OBJECTIVE_C).chain(&headers).chain(&[PIPEWIRE]) {
        println!("cargo:rerun-if-changed={file}");
    }
    println!("cargo:rerun-if-changed=x264/x264.h");
    let source = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("x264");
    let build = PathBuf::from(env::var("OUT_DIR").unwrap()).join("x264-no-thp");
    let tools = cc::Build::new();
    let system = env::var("CARGO_CFG_TARGET_OS").unwrap();

    if !build.join("libx264.a").exists() {
        std::fs::create_dir_all(&build).unwrap();
        // The compiler and archiver cargo picked for the target, so cross builds configure x264 the same way.
        run(Command::new(source.join("configure"))
            .current_dir(&build)
            .args(["--enable-static", "--enable-pic", "--disable-cli", "--disable-opencl", "--bit-depth=8"])
            .arg(format!("--host={}-{}", env::var("CARGO_CFG_TARGET_ARCH").unwrap(), x264_system(&system)))
            .env("CC", words(&tools.get_compiler().to_command()))
            .env("AR", words(&tools.get_archiver()))
            .env("RANLIB", words(&tools.get_ranlib())));
        // x264 explicitly requests huge pages for frame buffers. On fragmented Linux hosts
        // the kernel can spend hundreds of milliseconds compacting memory during a drag.
        if system == "linux" {
            let config = build.join("config.h");
            let flags = std::fs::read_to_string(&config).unwrap();
            std::fs::write(config, flags.replace("#define HAVE_THP 1", "#define HAVE_THP 0")).unwrap();
        }
        run(Command::new("make")
            .current_dir(&build)
            .arg(format!("-j{}", env::var("NUM_JOBS").unwrap()))
            .arg("libx264.a"));
    }

    let mut encoders = cc::Build::new();
    encoders.files(ENCODERS).include(&source).include(&build).include("nv-codec-headers/include");
    if system == "windows" {
        // NVIDIA's loader casts what GetProcAddress gives to each function's type, as it has to.
        encoders.flag("-Wno-cast-function-type");
    }
    if system == "linux" {
        encoders.files(VAAPI).include(LIBVA).include(libva_version());
    }
    encoders.compile("encoder");
    if system == "linux" {
        cc::Build::new()
            .file(PIPEWIRE)
            .include("pipewire/src")
            .include("pipewire/spa/include")
            .compile("pipewire_stream");
    }
    if system == "macos" {
        cc::Build::new().files(OBJECTIVE_C).include("src/stream").flag("-fobjc-arc").compile("macos");
        for framework in FRAMEWORKS {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
    println!("cargo:rustc-link-search=native={}", build.display());
    println!("cargo:rustc-link-lib=static=x264");
}
