//! `udtk-asmc` — command line driver for the zero-LLVM `udtk-asm-llvm` backend.
//!
//! ```text
//! udtk-asmc build <input.rs|input.uir> -o <output> [--target windows|android] [--shared]
//!                 [--no-opt] [--emit-obj]
//! udtk-asmc emit-ir <input.rs>
//! udtk-asmc run <input.rs|input.uir>
//! udtk-asmc bench
//! ```
//!
//! `build` walks the whole pipeline — frontend, `.uir` IR, the hand-written assembly passes
//! (`uasm_opt_func` → `uasm_regalloc` → `uasm_emit_x64`/`uasm_emit_arm64`), the native
//! PE/COFF or ELF64 object writer, and the direct linker. Every stage is timed in
//! microseconds so the overhead of each phase is visible.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use udtk_asm_llvm::{
    compile_module, linker, parser, rust_frontend, CompiledModule, ModuleIr, Target,
};

const USAGE: &str = "\
udtk-asmc — zero-LLVM native compiler (hand-written x86-64 assembly backend)

USAGE:
    udtk-asmc build <input.rs|input.uir> [-o <output>] [options]
    udtk-asmc emit-ir <input.rs|input.uir> [--no-opt]
    udtk-asmc run <input.rs|input.uir> [--target windows|android]
    udtk-asmc bench
    udtk-asmc help | version

BUILD OPTIONS:
    -o, --output <path>   output artifact (default: input stem + .exe/.so/no suffix)
        --target <triple> windows (default) or android
        --shared          build an Android `-shared` module instead of an executable
        --no-opt          skip the assembly IR optimizer
        --emit-obj        keep the intermediate object file next to the output

EXAMPLES:
    udtk-asmc build hello.rs -o hello.exe && ./hello.exe
    udtk-asmc build lib.rs --target android --shared -o libcode.so
    udtk-asmc emit-ir fib.rs
    udtk-asmc bench
";

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match dispatch(&args) {
        Ok(code) => std::process::exit(code),
        Err(message) => {
            eprintln!("udtk-asmc: {message}");
            std::process::exit(2);
        }
    }
}

fn dispatch(args: &[String]) -> Result<i32, String> {
    let Some(command) = args.first() else {
        print!("{USAGE}");
        return Ok(0);
    };
    let rest = &args[1..];
    match command.as_str() {
        "build" => command_build(rest),
        "emit-ir" | "emit_ir" => command_emit_ir(rest),
        "run" => command_run(rest),
        "bench" => command_bench(rest),
        "help" | "-h" | "--help" => {
            print!("{USAGE}");
            Ok(0)
        }
        "version" | "-V" | "--version" => {
            println!("udtk-asmc {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        other => Err(format!(
            "unknown subcommand '{other}'; run `udtk-asmc help` for the list"
        )),
    }
}

fn target_name(target: Target) -> &'static str {
    match target {
        Target::WindowsX64 => "windows-x86_64",
        Target::AndroidArm64 => "android-aarch64",
    }
}

// ---------------------------------------------------------------------------------------
// build
// ---------------------------------------------------------------------------------------

#[derive(Debug)]
struct BuildOptions {
    input: PathBuf,
    output: PathBuf,
    target: Target,
    shared: bool,
    optimize: bool,
    emit_obj: bool,
}

fn parse_build_options(args: &[String]) -> Result<BuildOptions, String> {
    let mut input: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut target = Target::WindowsX64;
    let mut shared = false;
    let mut optimize = true;
    let mut emit_obj = false;

    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "-o" | "--output" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "-o needs a path".to_string())?;
                output = Some(PathBuf::from(value));
            }
            "--target" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "--target needs `windows` or `android`".to_string())?;
                target = match value.as_str() {
                    "windows" | "windows-x86_64" | "x86_64" | "win" => Target::WindowsX64,
                    "android" | "android-aarch64" | "aarch64" | "arm64" => Target::AndroidArm64,
                    other => {
                        return Err(format!(
                            "unknown target '{other}'; use `windows` or `android`"
                        ))
                    }
                };
            }
            "--shared" => shared = true,
            "--no-opt" => optimize = false,
            "--emit-obj" => emit_obj = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option '{flag}' (see `udtk-asmc help`)"))
            }
            path => {
                if input.is_some() {
                    return Err(format!("unexpected extra input '{path}'"));
                }
                input = Some(PathBuf::from(path));
            }
        }
        index += 1;
    }

    let input = input.ok_or_else(|| "build needs an input file".to_string())?;
    if !input.is_file() {
        return Err(format!("input '{}' was not found", input.display()));
    }
    if target == Target::WindowsX64 && shared {
        return Err("--shared only applies to --target android".to_string());
    }

    let output = output.unwrap_or_else(|| default_output(&input, target, shared));
    Ok(BuildOptions {
        input,
        output,
        target,
        shared,
        optimize,
        emit_obj,
    })
}

fn default_output(input: &Path, target: Target, shared: bool) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "a".to_string());
    let name = match (target, shared) {
        (Target::WindowsX64, _) => format!("{stem}.exe"),
        (Target::AndroidArm64, true) => format!("{stem}.so"),
        (Target::AndroidArm64, false) => stem,
    };
    input.with_file_name(name)
}

/// Reads either Rust source (`.rs`) or textual IR (`.uir`) into module IR.
fn load_module(path: &Path, source: &str) -> Result<ModuleIr, String> {
    let extension = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if extension == "uir" {
        parser::parse_uir(source)
    } else {
        rust_frontend::compile_rust_source(source)
    }
}

/// Hand-off to the native object writers (`obj_coff` / `obj_elf64`), which return the whole
/// object image as bytes; the driver only decides where it lands.
fn write_object(module: &CompiledModule, path: &Path) -> Result<(), String> {
    let bytes = match module.target {
        Target::WindowsX64 => udtk_asm_llvm::obj_coff::write_coff_obj(module)?,
        Target::AndroidArm64 => udtk_asm_llvm::obj_elf64::write_elf64_obj(module)?,
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("could not create '{}': {e}", parent.display()))?;
    }
    fs::write(path, &bytes).map_err(|e| format!("could not write '{}': {e}", path.display()))
}

struct Timing {
    frontend: Duration,
    codegen: Duration,
    object: Duration,
    link: Duration,
    folded: u64,
    lowered_ops: usize,
    object_bytes: u64,
}

struct BuildResult {
    module: ModuleIr,
    compiled: CompiledModule,
    object_path: PathBuf,
    timing: Timing,
}

fn compile_and_link(options: &BuildOptions) -> Result<BuildResult, String> {
    let source = fs::read_to_string(&options.input)
        .map_err(|e| format!("could not read '{}': {e}", options.input.display()))?;

    let started = Instant::now();
    let mut module = load_module(&options.input, &source)?;
    let frontend = started.elapsed();
    let lowered_ops: usize = module.funcs.iter().map(|f| f.insts.len()).sum();

    if !options.shared {
        let has_main = module
            .funcs
            .iter()
            .any(|f| f.name == "main" && (f.flags & udtk_asm_llvm::abi::FUNC_EXTERN) == 0);
        if !has_main {
            return Err(format!(
                "'{}' defines no `main`; the {} entry point needs one (`pub fn main() -> i64`)",
                options.input.display(),
                target_name(options.target)
            ));
        }
    }

    let started = Instant::now();
    let compiled = compile_module(&mut module, options.target, options.optimize)?;
    let codegen = started.elapsed();

    let object_path = object_path_for(&options.output);
    let started = Instant::now();
    write_object(&compiled, &object_path)?;
    let object = started.elapsed();
    let object_bytes = fs::metadata(&object_path).map(|m| m.len()).unwrap_or(0);

    let started = Instant::now();
    match options.target {
        Target::WindowsX64 => linker::link_windows_exe(&object_path, &options.output)?,
        Target::AndroidArm64 => {
            linker::link_android_bin(&object_path, &options.output, options.shared)?
        }
    }
    let link = started.elapsed();

    if !options.emit_obj {
        let _ = fs::remove_file(&object_path);
    }

    let folded = compiled.funcs.iter().map(|f| f.folded_ops).sum();
    Ok(BuildResult {
        module,
        compiled,
        object_path,
        timing: Timing {
            frontend,
            codegen,
            object,
            link,
            folded,
            lowered_ops,
            object_bytes,
        },
    })
}

fn object_path_for(output: &Path) -> PathBuf {
    let mut object = output.to_path_buf();
    let extension = match output
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
        .as_str()
    {
        "exe" => "obj".to_string(),
        "so" => "o".to_string(),
        _ => "o".to_string(),
    };
    object.set_extension(extension);
    object
}

fn command_build(args: &[String]) -> Result<i32, String> {
    let options = parse_build_options(args)?;
    let result = compile_and_link(&options)?;
    let timing = &result.timing;
    let defined = result
        .module
        .funcs
        .iter()
        .filter(|f| (f.flags & udtk_asm_llvm::abi::FUNC_EXTERN) == 0)
        .count();
    let declared = result.module.funcs.len() - defined;
    let code_bytes: usize = result.compiled.funcs.iter().map(|f| f.code.len()).sum();

    println!("input       {}", options.input.display());
    println!(
        "target      {} ({})",
        target_name(options.target),
        if options.shared { "shared module" } else { "executable" }
    );
    println!("functions   {defined} defined, {declared} extern");
    println!(
        "frontend    {} lowered IR ops in {}",
        timing.lowered_ops,
        micros(timing.frontend)
    );
    println!(
        "codegen     {} machine bytes in {} ({} ops folded{})",
        code_bytes,
        micros(timing.codegen),
        timing.folded,
        if options.optimize { "" } else { ", optimizer off" }
    );
    println!(
        "object      {} B in {} -> {}",
        timing.object_bytes,
        micros(timing.object),
        if options.emit_obj {
            result.object_path.display().to_string()
        } else {
            "(removed, pass --emit-obj to keep it)".to_string()
        }
    );
    println!(
        "link        {} in {}",
        bytes_label(&options.output),
        micros(timing.link)
    );
    println!("output      {}", options.output.display());
    Ok(0)
}

fn bytes_label(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(meta) => format!("{} B", meta.len()),
        Err(_) => "0 B".to_string(),
    }
}

fn micros(duration: Duration) -> String {
    let value = duration.as_secs_f64() * 1_000_000.0;
    if value >= 1000.0 {
        format!("{:.2} ms", value / 1000.0)
    } else {
        format!("{:.0} µs", value)
    }
}

// ---------------------------------------------------------------------------------------
// emit-ir
// ---------------------------------------------------------------------------------------

fn command_emit_ir(args: &[String]) -> Result<i32, String> {
    let mut input: Option<PathBuf> = None;
    let mut optimize = true;
    for arg in args {
        match arg.as_str() {
            "--no-opt" => optimize = false,
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(0);
            }
            path if !path.starts_with('-') => input = Some(PathBuf::from(path)),
            other => return Err(format!("unknown option '{other}'")),
        }
    }
    let input = input.ok_or_else(|| "emit-ir needs an input file".to_string())?;
    let source = fs::read_to_string(&input)
        .map_err(|e| format!("could not read '{}': {e}", input.display()))?;

    let mut module = load_module(&input, &source)?;
    let lowered_ops: usize = module.funcs.iter().map(|f| f.insts.len()).sum();
    println!("; ---- lowered .uir ({lowered_ops} ops) ----");
    print!("{}", parser::format_uir(&module));

    if !optimize {
        return Ok(0);
    }

    let target = Target::WindowsX64;
    let compiled = compile_module(&mut module, target, true)?;
    let optimized_ops: usize = module.funcs.iter().map(|f| f.insts.len()).sum();
    let folded: u64 = compiled.funcs.iter().map(|f| f.folded_ops).sum();
    println!();
    println!("; ---- optimized .uir ({optimized_ops} ops, {folded} folded) ----");
    print!("{}", parser::format_uir(&module));
    println!();
    println!("; lowered {lowered_ops} ops -> {optimized_ops} ops, {folded} ops folded");
    Ok(0)
}

// ---------------------------------------------------------------------------------------
// run
// ---------------------------------------------------------------------------------------

fn scratch_path(stem: &str, extension: &str) -> PathBuf {
    let mut path = env::temp_dir();
    path.push(format!(
        "udtk-asmc-{}-{}{}{}",
        std::process::id(),
        stem,
        if extension.is_empty() { "" } else { "." },
        extension
    ));
    path
}

fn command_run(args: &[String]) -> Result<i32, String> {
    let mut input: Option<PathBuf> = None;
    let mut target = Target::WindowsX64;
    let mut index = 0usize;
    while index < args.len() {
        match args[index].as_str() {
            "--target" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "--target needs `windows` or `android`".to_string())?;
                target = match value.as_str() {
                    "windows" | "windows-x86_64" => Target::WindowsX64,
                    "android" | "android-aarch64" | "arm64" => Target::AndroidArm64,
                    other => return Err(format!("unknown target '{other}'")),
                };
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(0);
            }
            path if !path.starts_with('-') => input = Some(PathBuf::from(path)),
            other => return Err(format!("unknown option '{other}'")),
        }
        index += 1;
    }
    let input = input.ok_or_else(|| "run needs an input file".to_string())?;
    if target == Target::AndroidArm64 {
        return Err(
            "`run` executes the Windows host binary; use `build --target android` and adb push"
                .to_string(),
        );
    }

    let stem = input
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "prog".to_string());
    let output = scratch_path(&stem, "exe");
    let options = BuildOptions {
        input,
        output: output.clone(),
        target,
        shared: false,
        optimize: true,
        emit_obj: false,
    };

    let started = Instant::now();
    let result = compile_and_link(&options);
    let total = started.elapsed();
    let result = match result {
        Ok(result) => result,
        Err(error) => {
            let _ = fs::remove_file(&output);
            return Err(error);
        }
    };

    let status = Command::new(&output)
        .status()
        .map_err(|e| format!("could not execute '{}': {e}", output.display()))?;
    let exit = status.code().unwrap_or(-1);
    let _ = fs::remove_file(&output);

    println!("compiled in {}", micros(total));
    println!(
        "  frontend {} / codegen {} / object {} / link {}",
        micros(result.timing.frontend),
        micros(result.timing.codegen),
        micros(result.timing.object),
        micros(result.timing.link)
    );
    println!("exit code {exit}");
    Ok(0)
}

// ---------------------------------------------------------------------------------------
// bench
// ---------------------------------------------------------------------------------------

struct BenchCase {
    name: &'static str,
    source: &'static str,
    rustc_source: &'static str,
    expected: i64,
}

const BENCH_CASES: &[BenchCase] = &[
    BenchCase {
        name: "fib(20) recursive",
        source: r#"
pub fn fib(n: i64) -> i64 {
    if n < 2 {
        return n;
    }
    fib(n - 1) + fib(n - 2)
}
pub fn main() -> i64 { fib(20) }
"#,
        rustc_source: r#"
#[inline(never)]
fn fib(n: i64) -> i64 {
    if n < 2 { return n; }
    fib(n - 1).wrapping_add(fib(n - 2))
}
fn main() { std::process::exit(std::hint::black_box(fib(std::hint::black_box(20))) as i32); }
"#,
        expected: 6765,
    },
    BenchCase {
        name: "factorial(20)",
        source: r#"
fn fact(n: i64) -> i64 {
    let mut acc = 1;
    let mut i = 2;
    while i <= n {
        acc = acc * i;
        i = i + 1;
    }
    acc
}
pub fn main() -> i64 { fact(20) }
"#,
        rustc_source: r#"
#[inline(never)]
fn fact(n: i64) -> i64 {
    let mut acc = 1i64;
    let mut i = 2i64;
    while i <= n {
        acc = acc.wrapping_mul(i);
        i += 1;
    }
    acc
}
fn main() { std::process::exit(std::hint::black_box(fact(std::hint::black_box(20))) as i32); }
"#,
        expected: 2_432_902_008_176_640_000,
    },
    BenchCase {
        name: "gcd(1071,462)",
        source: r#"
fn gcd(a: i64, b: i64) -> i64 {
    let mut x = a;
    let mut y = b;
    while y != 0 {
        let t = y;
        y = x % y;
        x = t;
    }
    x
}
pub fn main() -> i64 { gcd(1071, 462) }
"#,
        rustc_source: r#"
#[inline(never)]
fn gcd(a: i64, b: i64) -> i64 {
    let mut x = a;
    let mut y = b;
    while y != 0 {
        let t = y;
        y = x % y;
        x = t;
    }
    x
}
fn main() { std::process::exit(gcd(std::hint::black_box(1071), std::hint::black_box(462)) as i32); }
"#,
        expected: 21,
    },
    BenchCase {
        name: "fnv1a(1000)",
        source: r#"
fn fnv1a(n: i64) -> i64 {
    let mut h = 0xcbf29ce484222325;
    let mut i = 0;
    while i < n {
        h = h ^ i;
        h = h * 0x100000001b3;
        i = i + 1;
    }
    h
}
pub fn main() -> i64 { fnv1a(1000) }
"#,
        rustc_source: r#"
#[inline(never)]
fn fnv1a(n: i64) -> i64 {
    let mut h = 0xcbf29ce484222325u64 as i64;
    let mut i = 0i64;
    while i < n {
        h ^= i;
        h = h.wrapping_mul(0x100000001b3i64);
        i += 1;
    }
    h
}
fn main() { std::process::exit(fnv1a(std::hint::black_box(1000)) as i32); }
"#,
        expected: -7_454_365_924_157_856_291,
    },
    BenchCase {
        name: "bubble sort sum",
        source: r#"
fn bubble_sum() -> i64 {
    let mut a = [0i64; 8];
    let mut i = 0;
    while i < 8 {
        a[i] = (8 - i) * 3;
        i = i + 1;
    }
    let mut pass = 0;
    while pass < 7 {
        let mut j = 0;
        while j < 7 - pass {
            if a[j] > a[j + 1] {
                let tmp = a[j];
                a[j] = a[j + 1];
                a[j + 1] = tmp;
            }
            j = j + 1;
        }
        pass = pass + 1;
    }
    let mut sum = 0;
    let mut k = 0;
    while k < 8 {
        sum = sum + a[k];
        k = k + 1;
    }
    sum
}
pub fn main() -> i64 { bubble_sum() }
"#,
        rustc_source: r#"
#[inline(never)]
fn bubble_sum() -> i64 {
    let mut a = [0i64; 8];
    for i in 0..8 {
        a[i] = (8 - i as i64) * 3;
    }
    for pass in 0..7 {
        for j in 0..(7 - pass) {
            if a[j] > a[j + 1] {
                a.swap(j, j + 1);
            }
        }
    }
    a.iter().sum()
}
fn main() { std::process::exit(std::hint::black_box(bubble_sum()) as i32); }
"#,
        expected: 108,
    },
];

fn command_bench(args: &[String]) -> Result<i32, String> {
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(0);
            }
            other => return Err(format!("unknown option '{other}'")),
        }
    }

    println!(
        "{:<20} {:>10} {:>10} {:>10} {:>10} {:>9} {:>6} {:>10}",
        "benchmark", "frontend", "IR→ASM", "obj+link", "total", "exit", "match", "rustc"
    );
    println!("{}", "-".repeat(96));

    let mut failures = 0usize;
    let mut asmc_total = Duration::ZERO;
    let mut rustc_total = Duration::ZERO;
    let mut rustc_available = true;

    for case in BENCH_CASES {
        let started = Instant::now();
        let module = match rust_frontend::compile_rust_source(case.source) {
            Ok(module) => module,
            Err(error) => {
                println!("{:<20} frontend error: {error}", case.name);
                failures += 1;
                continue;
            }
        };
        let frontend = started.elapsed();

        let mut module_copy = module.clone();
        let started = Instant::now();
        let compiled = compile_module(&mut module_copy, Target::WindowsX64, true);
        let codegen = started.elapsed();
        let compiled = match compiled {
            Ok(compiled) => compiled,
            Err(error) => {
                println!("{:<20} codegen error: {error}", case.name);
                failures += 1;
                continue;
            }
        };

        let object = scratch_path(&format!("bench-{}-obj", sanitize(case.name)), "obj");
        let executable = scratch_path(&format!("bench-{}", sanitize(case.name)), "exe");
        let started = Instant::now();
        if let Err(error) = write_object(&compiled, &object) {
            println!("{:<20} object error: {error}", case.name);
            failures += 1;
            continue;
        }
        if let Err(error) = linker::link_windows_exe(&object, &executable) {
            println!("{:<20} link error: {error}", case.name);
            let _ = fs::remove_file(&object);
            failures += 1;
            continue;
        }
        let build_tail = started.elapsed();

        let status = Command::new(&executable).status();
        let _ = fs::remove_file(&object);
        let _ = fs::remove_file(&executable);

        let exit = status.map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
        let expected_exit = case.expected as i32;
        let matches = exit == expected_exit;
        if !matches {
            failures += 1;
        }

        // Reference: the same program through `rustc -O`.
        let rustc_time = if rustc_available {
            match time_rustc(case) {
                Ok(duration) => {
                    rustc_total += duration;
                    micros(duration)
                }
                Err(_) => {
                    rustc_available = false;
                    "-".to_string()
                }
            }
        } else {
            "-".to_string()
        };

        asmc_total += frontend + codegen + build_tail;
        println!(
            "{:<20} {:>10} {:>10} {:>10} {:>10} {:>9} {:>6} {:>10}",
            case.name,
            micros(frontend),
            micros(codegen),
            micros(build_tail),
            micros(frontend + codegen + build_tail),
            exit,
            if matches { "ok" } else { "FAIL" },
            rustc_time
        );
    }

    println!("{}", "-".repeat(96));
    println!(
        "udtk-asmc total compile+link {} vs rustc total {} ({}x)",
        micros(asmc_total),
        micros(rustc_total),
        if rustc_total > Duration::ZERO {
            format!(
                "{:.1}",
                rustc_total.as_secs_f64() / asmc_total.as_secs_f64().max(f64::EPSILON)
            )
        } else {
            "n/a".to_string()
        }
    );
    if failures > 0 {
        println!("{failures} benchmark(s) did not match the expected exit code");
        return Ok(1);
    }
    Ok(0)
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// Compiles and links one benchmark program, returning its exit code.
fn time_rustc(case: &BenchCase) -> Result<Duration, String> {
    let stem = sanitize(case.name);
    let source_path = scratch_path(&format!("bench-{stem}"), "rs");
    let binary = scratch_path(&format!("rustc-{stem}"), "exe");
    fs::write(&source_path, case.rustc_source).map_err(|e| e.to_string())?;

    let started = Instant::now();
    let output = Command::new("rustc")
        .args([
            "-O",
            "-C",
            "panic=abort",
            "--edition",
            "2021",
            "-o",
            &binary.to_string_lossy(),
            &source_path.to_string_lossy(),
        ])
        .output();
    let elapsed = started.elapsed();
    let _ = fs::remove_file(&source_path);

    let output = match output {
        Ok(output) => output,
        Err(_) => return Err("rustc unavailable".to_string()),
    };
    if !output.status.success() {
        let _ = fs::remove_file(&binary);
        return Err("rustc failed".to_string());
    }
    let _ = Command::new(&binary).status();
    let _ = fs::remove_file(&binary);
    Ok(elapsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_outputs_follow_the_target() {
        let input = PathBuf::from("examples/hello.rs");
        assert_eq!(
            default_output(&input, Target::WindowsX64, false),
            PathBuf::from("examples/hello.exe")
        );
        assert_eq!(
            default_output(&input, Target::AndroidArm64, false),
            PathBuf::from("examples/hello")
        );
        assert_eq!(
            default_output(&input, Target::AndroidArm64, true),
            PathBuf::from("examples/hello.so")
        );
    }

    #[test]
    fn object_paths_sit_next_to_the_artifact() {
        assert_eq!(
            object_path_for(Path::new("out/app.exe")),
            PathBuf::from("out/app.obj")
        );
        assert_eq!(
            object_path_for(Path::new("out/app.so")),
            PathBuf::from("out/app.o")
        );
        assert_eq!(
            object_path_for(Path::new("out/app")),
            PathBuf::from("out/app.o")
        );
    }

    #[test]
    fn build_options_parse_targets_and_flags() {
        let args: Vec<String> = ["a.rs", "-o", "a.exe", "--target", "android", "--shared"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // `a.rs` does not exist, so parsing stops at the input check.
        let error = parse_build_options(&args).unwrap_err();
        assert!(error.contains("was not found"), "got: {error}");

        let unknown: Vec<String> = ["--nope".to_string()].into_iter().collect();
        let error = parse_build_options(&unknown).unwrap_err();
        assert!(error.contains("unknown option"), "got: {error}");
    }

    #[test]
    fn bench_cases_stay_inside_the_frontend_limits() {
        for case in BENCH_CASES {
            let module = rust_frontend::compile_rust_source(case.source)
                .unwrap_or_else(|e| panic!("{}: {e}", case.name));
            assert!(
                module.funcs.iter().any(|f| f.name == "main"),
                "{} has no main",
                case.name
            );
            for function in &module.funcs {
                assert!(
                    function.vreg_count <= 240,
                    "{}: {} uses {} vregs",
                    case.name,
                    function.name,
                    function.vreg_count
                );
            }
            // The `.uir` printer must round-trip every benchmark program.
            let text = parser::format_uir(&module);
            let reparsed = parser::parse_uir(&text)
                .unwrap_or_else(|e| panic!("{}: {e}", case.name));
            assert_eq!(reparsed.funcs.len(), module.funcs.len());
        }
    }

    #[test]
    fn usage_text_lists_every_subcommand() {
        for command in ["build", "emit-ir", "run", "bench"] {
            assert!(USAGE.contains(command), "missing {command} in usage");
        }
    }
}
