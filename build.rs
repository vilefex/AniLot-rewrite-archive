fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("slint compile failed");

    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os == "android" {
        // Slint/Skia's Android native objects use libc++; package the matching NDK
        // libc++_shared.so in the APK and keep it as an explicit DT_NEEDED dependency.
        println!("cargo:rustc-link-lib=dylib=c++_shared");
    }
    if os == "macos" || os == "ios" {
        // Нативный видеовывод и системные вызовы Apple: Objective-C поверх AVFoundation.
        cc::Build::new()
            .file("platform/apple/anilot_av.m")
            .flag("-fobjc-arc")
            .compile("anilot_av");
        for fw in ["Foundation", "AVFoundation", "CoreMedia", "CoreVideo", "QuartzCore"] {
            println!("cargo:rustc-link-lib=framework={fw}");
        }
        if os == "ios" {
            println!("cargo:rustc-link-lib=framework=UIKit");
        } else {
            println!("cargo:rustc-link-lib=framework=AppKit");
        }
    }
    println!("cargo:rerun-if-changed=platform/apple/anilot_av.m");
    println!("cargo:rerun-if-changed=ui");
}
