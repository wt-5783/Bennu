//! 超大 JPEG 逐行解码用系统的 libjpeg-turbo（为什么见 `src/image_decode/jpeg_rows.c`）。
//! 头文件和库由 pkg-config 找；打包流水线要装它的开发文件。

fn main() {
    println!("cargo:rerun-if-changed=src/image_decode/jpeg_rows.c");
    // 什么时候静态链见 Cargo.toml 的 `static-libjpeg`。pkg-config 的静态模式不肯静态链 /usr 下的库，
    // 这时链接参数自己给；动态链接同样延后到 `bennu_jpeg_rows` 编译后再输出，避免 GNU ld 按单遍顺序
    // 丢弃 `libbennu_jpeg_rows.a` 对 `libjpeg` 的符号引用。
    let static_libjpeg = std::env::var_os("CARGO_FEATURE_STATIC_LIBJPEG").is_some();
    let libjpeg = pkg_config::Config::new()
        .atleast_version("1.2.1")
        .cargo_metadata(false)
        .probe("libjpeg")
        .expect("libjpeg-turbo development files are needed (pkg-config libjpeg)");
    let mut build = cc::Build::new();
    build.file("src/image_decode/jpeg_rows.c");
    for include in &libjpeg.include_paths {
        build.include(include);
    }
    build.compile("bennu_jpeg_rows");
    if static_libjpeg {
        let libdir =
            pkg_config::get_variable("libjpeg", "libdir").expect("libjpeg.pc names its libdir");
        println!("cargo:rustc-link-search=native={libdir}");
        println!("cargo:rustc-link-lib=static=jpeg");
    } else {
        for link_path in &libjpeg.link_paths {
            println!("cargo:rustc-link-search=native={}", link_path.display());
        }
        for lib in &libjpeg.libs {
            println!("cargo:rustc-link-lib={lib}");
        }
    }
}
