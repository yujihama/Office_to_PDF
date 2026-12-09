//! `officelite-pdf`: convert .docx / .xlsx / .pptx files to PDF.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use officelite_core::raster::{ImageFormat, ImageOptions};
use officelite_core::{Converter, Format, Options, Stats};

const USAGE: &str = "\
officelite-pdf - fast Office (.docx/.xlsx/.pptx) to PDF converter

USAGE:
    officelite-pdf [OPTIONS] <INPUT>...

ARGS:
    <INPUT>...            Office file(s) and/or directories (searched recursively)

OPTIONS:
    -o, --output <PATH>   Output file (single input) or output directory (several inputs)
    -f, --format <FMT>    pdf (default), png or jpeg: images are written one per page as
                          <name>-1.png, <name>-2.png, ...
        --dpi <N>         Image resolution in dots per inch (default 150)
        --quality <1-100> JPEG quality (default 90)
    -w, --workers <N>     Files converted in parallel (default: number of CPU cores)
        --compress <0-9>  PDF compression level; lower = less CPU, bigger files (default 3)
        --gridlines <on|off>  Force spreadsheet gridlines on/off (default: as set in the sheet)
        --fit-width       Shrink wide spreadsheets to one page width
        --sheet-layout <LAYOUT>
                          Spreadsheet page layout (default: print = the workbook's print settings).
                          auto: one page while readable, else readable pages split at natural
                          boundaries; one-page: always one page; content: one page as large as the sheet;
                          rows / columns / flow: see --sheet
        --min-font <pt>   auto layout: smallest typical text size after shrinking (default 7)
        --sheet <RULE>    Settings for one sheet (repeatable), e.g.
                            --sheet \"List:layout=rows,repeat-rows=1:2\"
                            --sheet \"#3:layout=flow\"   --sheet \"*:min-font=8\"   --sheet \"Memo:skip\"
                          layouts: print, auto, one-page, content, rows (long table),
                          columns (wide table), flow (diagram); other keys: range=A1:K300,
                          repeat-rows=1:2, repeat-cols=A:B, overlap=10%, min-font=8, skip
        --sheet-rules <FILE>  Read --sheet rules from a file, one per line
        --describe        Print how each sheet is laid out (sheet names, pattern, cell range of
                          every page) as JSON and exit without converting
        --max-pages <N>   Stop after N pages per document
        --lang <TAG>      Glyph style for Chinese characters: ja, zh-CN, zh-TW, ko (default: detect)
        --font-dir <DIR>  Additional font directory (repeatable; also OFFICELITE_FONT_DIRS)
        --list-fonts      Print the font families that were found and exit
        --json            Print results as JSON
    -q, --quiet           Only print errors
    -h, --help            Show this help
    -V, --version         Show the version
";

struct Job {
    input: PathBuf,
    output: PathBuf,
}

struct Outcome {
    result: Result<(Stats, Vec<PathBuf>), String>,
    ms: f64,
}

fn is_office(p: &Path) -> bool {
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    !name.starts_with("~$") && Format::from_name(name).is_some()
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            walk(&p, out);
        } else if is_office(&p) {
            out.push(p);
        }
    }
}

fn collect_jobs(inputs: &[PathBuf], output: Option<&Path>) -> Result<Vec<Job>, String> {
    if inputs.len() == 1 && inputs[0].is_file() {
        let input = inputs[0].clone();
        let out = match output {
            Some(o) if o.is_dir() => o.join(input.file_stem().unwrap_or_default()).with_extension("pdf"),
            Some(o) => o.to_path_buf(),
            None => input.with_extension("pdf"),
        };
        return Ok(vec![Job { input, output: out }]);
    }
    let mut jobs: Vec<Job> = Vec::new();
    for inp in inputs {
        if inp.is_dir() {
            let mut files = Vec::new();
            walk(inp, &mut files);
            for f in files {
                let rel = f.strip_prefix(inp).unwrap_or(&f).with_extension("pdf");
                let out = match output {
                    Some(o) => o.join(rel),
                    None => f.with_extension("pdf"),
                };
                jobs.push(Job { input: f, output: out });
            }
        } else if inp.is_file() {
            let out = match output {
                Some(o) => o.join(inp.file_stem().unwrap_or_default()).with_extension("pdf"),
                None => inp.with_extension("pdf"),
            };
            jobs.push(Job { input: inp.clone(), output: out });
        } else {
            return Err(format!("input not found: {}", inp.display()));
        }
    }
    // `report.docx` and `report.xlsx` in one folder must not overwrite each other.
    let mut seen: std::collections::HashMap<PathBuf, usize> = std::collections::HashMap::new();
    for j in &jobs {
        *seen.entry(j.output.clone()).or_default() += 1;
    }
    for j in jobs.iter_mut() {
        if seen[&j.output] > 1 {
            let stem = j.input.file_stem().and_then(|s| s.to_str()).unwrap_or("out").to_string();
            let ext = j.input.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
            j.output = j.output.with_file_name(format!("{}_{}.pdf", stem, ext));
        }
    }
    Ok(jobs)
}

fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for ch in s.chars() {
        match ch {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut output: Option<PathBuf> = None;
    let mut workers: Option<usize> = None;
    let mut opts = Options::default();
    let mut font_dirs: Vec<PathBuf> = Vec::new();
    let (mut json, mut quiet, mut list_fonts, mut describe) = (false, false, false, false);
    let mut image: Option<ImageOptions> = None;
    let (mut dpi, mut quality): (Option<f32>, Option<u8>) = (None, None);

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = |name: &str| -> Result<String, i32> {
            args.next().ok_or_else(|| {
                eprintln!("error: {} needs a value", name);
                2
            })
        };
        macro_rules! val {
            ($n:expr) => {
                match value($n) {
                    Ok(v) => v,
                    Err(c) => return c,
                }
            };
        }
        match a.as_str() {
            "-h" | "--help" => {
                print!("{}", USAGE);
                return 0;
            }
            "-V" | "--version" => {
                println!("officelite-pdf {}", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            "-o" | "--output" => output = Some(PathBuf::from(val!("--output"))),
            "-f" | "--format" => {
                let v = val!("--format");
                if v.eq_ignore_ascii_case("pdf") {
                    image = None;
                } else if let Some(f) = ImageFormat::parse(&v) {
                    image = Some(ImageOptions { format: f, ..ImageOptions::default() });
                } else {
                    eprintln!("error: unknown format {} (use pdf, png or jpeg)", v);
                    return 2;
                }
            }
            "--dpi" => match val!("--dpi").parse::<f32>() {
                Ok(d) if d >= 1.0 && d <= 2400.0 => dpi = Some(d),
                _ => {
                    eprintln!("error: --dpi must be between 1 and 2400");
                    return 2;
                }
            },
            "--quality" => match val!("--quality").parse::<u8>() {
                Ok(q) if (1..=100).contains(&q) => quality = Some(q),
                _ => {
                    eprintln!("error: --quality must be between 1 and 100");
                    return 2;
                }
            },
            "-w" | "--workers" => workers = val!("--workers").parse().ok().filter(|n| *n > 0),
            "--compress" => opts.compress_level = val!("--compress").parse().unwrap_or(3).min(9),
            "--gridlines" => opts.sheet_gridlines = Some(matches!(val!("--gridlines").as_str(), "on" | "1" | "true" | "yes")),
            "--fit-width" => opts.sheet_fit_width = true,
            "--sheet-layout" => {
                let v = val!("--sheet-layout");
                opts.sheet_layout = match officelite_core::SheetLayout::parse(&v) {
                    Some(l) => l,
                    None => {
                        eprintln!("error: unknown --sheet-layout '{}': use print, auto, one-page, content, rows, columns or flow", v);
                        return 2;
                    }
                }
            }
            "--min-font" => {
                let v = val!("--min-font");
                opts.sheet_min_font = match v.parse::<f32>() {
                    Ok(f) if (1.0..=72.0).contains(&f) => f,
                    _ => {
                        eprintln!("error: --min-font must be a size in points between 1 and 72, got '{}'", v);
                        return 2;
                    }
                }
            }
            "--sheet" => match officelite_core::sheet_rules::SheetRule::parse(&val!("--sheet")) {
                Ok(r) => opts.sheet_rules.push(r),
                Err(e) => {
                    eprintln!("error: --sheet {}", e);
                    return 2;
                }
            },
            "--sheet-rules" => {
                let path = val!("--sheet-rules");
                let rules = std::fs::read_to_string(&path).map_err(|e| e.to_string()).and_then(|t| officelite_core::sheet_rules::SheetRule::parse_lines(&t));
                match rules {
                    Ok(r) => opts.sheet_rules.extend(r),
                    Err(e) => {
                        eprintln!("error: --sheet-rules {}: {}", path, e);
                        return 2;
                    }
                }
            }
            "--describe" => describe = true,
            "--max-pages" => opts.max_pages = val!("--max-pages").parse().unwrap_or(0),
            "--lang" => opts.language = Some(val!("--lang")),
            "--font-dir" => font_dirs.push(PathBuf::from(val!("--font-dir"))),
            "--list-fonts" => list_fonts = true,
            "--json" => json = true,
            "-q" | "--quiet" => quiet = true,
            // Accepted for compatibility with the previous Python CLI; the native engine has a single backend.
            "--backend" | "--mode" | "--max-image-px" => {
                let _ = val!("option");
            }
            s if s.starts_with('-') && s.len() > 1 => {
                eprintln!("error: unknown option {}\n\n{}", s, USAGE);
                return 2;
            }
            _ => inputs.push(PathBuf::from(a)),
        }
    }

    if !font_dirs.is_empty() {
        let mut all = font_dirs.clone();
        if let Some(v) = std::env::var_os("OFFICELITE_FONT_DIRS") {
            all.extend(std::env::split_paths(&v));
        }
        // SAFETY: single-threaded at this point (no worker threads started yet).
        unsafe { std::env::set_var("OFFICELITE_FONT_DIRS", std::env::join_paths(all).unwrap_or_default()) };
    }
    if list_fonts {
        let conv = Converter::new(opts);
        for f in conv.fonts().families() {
            println!("{}", f);
        }
        return 0;
    }
    if inputs.is_empty() {
        eprint!("{}", USAGE);
        return 2;
    }
    let jobs = match collect_jobs(&inputs, output.as_deref()) {
        Ok(j) if !j.is_empty() => j,
        Ok(_) => {
            eprintln!("error: no .docx / .xlsx / .pptx files found");
            return 1;
        }
        Err(e) => {
            eprintln!("error: {}", e);
            return 1;
        }
    };

    if describe {
        let conv = Converter::new(opts);
        let img = image.clone().map(|mut i| {
            if let Some(d) = dpi {
                i.dpi = d;
            }
            i
        });
        let mut items = Vec::new();
        let mut status = 0;
        for j in &jobs {
            let result = std::fs::read(&j.input).map_err(|e| e.to_string()).and_then(|d| conv.describe_sheets(&d, j.input.to_str(), img.as_ref()).map_err(|e| e.to_string()));
            match result {
                Ok(r) => items.push(format!("  {{\"input\": {}, \"sheets\": {}}}", json_str(&j.input.to_string_lossy()), officelite_core::sheet_rules::reports_to_json(&r))),
                Err(e) => {
                    status = 1;
                    items.push(format!("  {{\"input\": {}, \"error\": {}}}", json_str(&j.input.to_string_lossy()), json_str(&e)));
                }
            }
        }
        println!("[\n{}\n]", items.join(",\n"));
        return status;
    }
    if let Some(img) = image.as_mut() {
        if let Some(d) = dpi {
            img.dpi = d;
        }
        if let Some(q) = quality {
            img.jpeg_quality = q;
        }
        img.compress_level = opts.compress_level;
    }
    let mut jobs = jobs;
    if image.is_some() {
        // Images: the output is a base name; pages become <base>-1.png, <base>-2.png, ...
        for j in jobs.iter_mut() {
            let ext = j.output.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            if matches!(ext.as_str(), "pdf" | "png" | "jpg" | "jpeg") {
                j.output.set_extension("");
            }
        }
    }

    let t0 = Instant::now();
    let conv = Converter::new(opts);
    let n_workers = workers.unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)).min(jobs.len()).max(1);
    let next = AtomicUsize::new(0);
    let outcomes: Mutex<Vec<Option<Outcome>>> = Mutex::new((0..jobs.len()).map(|_| None).collect());
    let work = || loop {
        let i = next.fetch_add(1, Ordering::Relaxed);
        if i >= jobs.len() {
            break;
        }
        let t = Instant::now();
        let result = match &image {
            None => conv.convert_file(&jobs[i].input, &jobs[i].output).map(|s| (s, vec![jobs[i].output.clone()])),
            Some(img) => conv.convert_file_to_images(&jobs[i].input, &jobs[i].output, img),
        }
        .map_err(|e| e.to_string());
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        outcomes.lock().unwrap()[i] = Some(Outcome { result, ms });
    };
    if n_workers == 1 {
        work();
    } else {
        std::thread::scope(|s| {
            for _ in 0..n_workers {
                s.spawn(work);
            }
        });
    }
    let wall_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let outcomes = outcomes.into_inner().unwrap();

    let mut failed = 0;
    if json {
        let mut items = Vec::new();
        for (j, o) in jobs.iter().zip(&outcomes) {
            let o = o.as_ref().unwrap();
            let common = format!("\"input\": {}, \"output\": {}, \"elapsed_ms\": {:.2}", json_str(&j.input.to_string_lossy()), json_str(&j.output.to_string_lossy()), o.ms);
            match &o.result {
                Ok((s, files)) => {
                    let files: Vec<String> = files.iter().map(|f| json_str(&f.to_string_lossy())).collect();
                    items.push(format!(
                        "    {{{}, \"ok\": true, \"format\": \"{}\", \"pages\": {}, \"output_bytes\": {}, \"pdf_size_bytes\": {}, \"files\": [{}]}}",
                        common,
                        s.format.as_str(),
                        s.pages,
                        s.pdf_bytes,
                        s.pdf_bytes,
                        files.join(", ")
                    ))
                }
                Err(e) => {
                    failed += 1;
                    items.push(format!("    {{{}, \"ok\": false, \"error\": {}}}", common, json_str(e)));
                }
            }
        }
        println!("{{\n  \"files\": {},\n  \"failed\": {},\n  \"workers\": {},\n  \"wall_time_ms\": {:.2},\n  \"results\": [\n{}\n  ]\n}}", jobs.len(), failed, n_workers, wall_ms, items.join(",\n"));
    } else {
        for (j, o) in jobs.iter().zip(&outcomes) {
            let o = o.as_ref().unwrap();
            match &o.result {
                Ok((s, files)) => {
                    if !quiet {
                        let target = if image.is_some() && files.len() > 1 {
                            format!("{} .. {}", files[0].display(), files[files.len() - 1].display())
                        } else {
                            files.first().map(|f| f.display().to_string()).unwrap_or_default()
                        };
                        println!("[OK] {} -> {} ({} p, {:.1} KiB, {:.1} ms)", j.input.display(), target, s.pages, s.pdf_bytes as f64 / 1024.0, o.ms);
                    }
                }
                Err(e) => {
                    failed += 1;
                    eprintln!("[FAIL] {}: {}", j.input.display(), e);
                }
            }
        }
        if !quiet && jobs.len() > 1 {
            println!("{} file(s), {} failed, {:.1} ms total, {} worker(s)", jobs.len(), failed, wall_ms, n_workers);
        }
    }
    if failed > 0 {
        1
    } else {
        0
    }
}
