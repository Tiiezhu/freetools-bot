use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use image::{ImageReader, RgbImage};
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;

#[derive(Debug, PartialEq, Eq)]
struct Args {
    model: PathBuf,
    input: PathBuf,
    output: PathBuf,
}

fn parse_args<I, S>(iter: I) -> Result<Args, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = iter.into_iter().skip(1);
    let (mut model, mut input, mut output) = (None, None, None);

    while let Some(flag) = args.next() {
        let key = flag.as_ref();
        let val = args
            .next()
            .ok_or_else(|| format!("missing value for {key}"))?;
        let val = val.as_ref().trim();
        if val.is_empty() {
            return Err(format!("empty value for {key}"));
        }
        match key {
            "--model" => model = Some(PathBuf::from(val)),
            "--input" => input = Some(PathBuf::from(val)),
            "--output" => output = Some(PathBuf::from(val)),
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    Ok(Args {
        model: model.ok_or_else(|| "missing --model".to_string())?,
        input: input.ok_or_else(|| "missing --input".to_string())?,
        output: output.ok_or_else(|| "missing --output".to_string())?,
    })
}

fn resolve_dylib_path(
    env_override: Option<&str>,
    exe_path: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(raw) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(raw));
    }
    let dir = exe_path
        .and_then(Path::parent)
        .ok_or_else(|| "cannot determine executable directory for libonnxruntime.so".to_string())?;
    Ok(dir.join("libonnxruntime.so"))
}

fn rgb_to_nchw(rgb: &[u8], width: usize, height: usize) -> Result<Vec<f32>, String> {
    let plane = width
        .checked_mul(height)
        .ok_or_else(|| "image dimensions overflow".to_string())?;
    let expected = plane
        .checked_mul(3)
        .ok_or_else(|| "image buffer size overflow".to_string())?;
    if rgb.len() != expected || plane == 0 {
        return Err(format!(
            "rgb length mismatch: got {}, expected {expected}",
            rgb.len()
        ));
    }

    let mut out = vec![0.0f32; expected];
    let (r_plane, gb) = out.split_at_mut(plane);
    let (g_plane, b_plane) = gb.split_at_mut(plane);
    const INV_255: f32 = 1.0 / 255.0;

    for (idx, px) in rgb.chunks_exact(3).enumerate() {
        r_plane[idx] = f32::from(px[0]) * INV_255;
        g_plane[idx] = f32::from(px[1]) * INV_255;
        b_plane[idx] = f32::from(px[2]) * INV_255;
    }
    Ok(out)
}

fn nchw_to_rgb(shape: &[i64], data: &[f32]) -> Result<(u32, u32, Vec<u8>), String> {
    if shape.len() != 4 || shape[0] != 1 || shape[1] != 3 || shape[2] <= 0 || shape[3] <= 0 {
        return Err(format!("unexpected output tensor shape: {shape:?}"));
    }
    let h = usize::try_from(shape[2]).map_err(|_| "invalid output height")?;
    let w = usize::try_from(shape[3]).map_err(|_| "invalid output width")?;
    let out_w = u32::try_from(w).map_err(|_| "output width exceeds u32")?;
    let out_h = u32::try_from(h).map_err(|_| "output height exceeds u32")?;
    let plane = w.checked_mul(h).ok_or("output dimensions overflow")?;
    let expected = plane.checked_mul(3).ok_or("output buffer overflow")?;
    if data.len() != expected {
        return Err(format!(
            "output data length mismatch: got {}, expected {expected}",
            data.len()
        ));
    }

    let r_plane = &data[..plane];
    let g_plane = &data[plane..plane * 2];
    let b_plane = &data[plane * 2..];

    let mut rgb = vec![0u8; expected];
    for (idx, px) in rgb.chunks_exact_mut(3).enumerate() {
        px[0] = to_u8(r_plane[idx]);
        px[1] = to_u8(g_plane[idx]);
        px[2] = to_u8(b_plane[idx]);
    }
    Ok((out_w, out_h, rgb))
}

#[inline]
fn to_u8(v: f32) -> u8 {
    if !v.is_finite() {
        return 0;
    }
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn run() -> Result<(), String> {
    let args = parse_args(env::args())?;
    let env_dylib = env::var("ORT_DYLIB_PATH").ok();
    let exe_path = env::current_exe().ok();
    let dylib = resolve_dylib_path(env_dylib.as_deref(), exe_path.as_deref())?;
    if !dylib.is_file() {
        return Err(format!(
            "ONNX Runtime library not found at {}",
            dylib.display()
        ));
    }
    if !args.model.is_file() {
        return Err(format!("model not found: {}", args.model.display()));
    }

    let t0 = Instant::now();
    let ort_env = ort::init_from(&dylib)
        .map_err(|e| format!("failed to load {}: {e}", dylib.display()))?
        .with_execution_providers([ort::ep::CPU::default().with_arena_allocator(true).build()])
        .build()
        .map_err(|e| format!("failed to init ORT env: {e}"))?;

    let mut session = Session::builder(&ort_env)
        .map_err(|e| format!("failed to create session builder: {e}"))?
        .with_optimization_level(GraphOptimizationLevel::All)
        .map_err(|e| format!("failed to set optimization level: {e}"))?
        .commit_from_file(&args.model)
        .map_err(|e| format!("failed to load model {}: {e}", args.model.display()))?;

    let img = ImageReader::open(&args.input)
        .map_err(|e| format!("failed to open input {}: {e}", args.input.display()))?
        .with_guessed_format()
        .map_err(|e| format!("failed to detect image format: {e}"))?
        .decode()
        .map_err(|e| format!("failed to decode image: {e}"))?
        .to_rgb8();

    let (in_w, in_h) = img.dimensions();
    let nchw = rgb_to_nchw(img.as_raw(), in_w as usize, in_h as usize)?;
    let input_tensor = Tensor::from_array(([1usize, 3, in_h as usize, in_w as usize], nchw))
        .map_err(|e| format!("failed to create input tensor: {e}"))?;

    let t_infer = Instant::now();
    let outputs = session
        .run(ort::inputs![input_tensor])
        .map_err(|e| format!("inference failed: {e}"))?;
    let infer_secs = t_infer.elapsed().as_secs_f64();

    if outputs.len() == 0 {
        return Err("model returned no outputs".into());
    }
    let (shape, data) = outputs[0]
        .try_extract_tensor::<f32>()
        .map_err(|e| format!("failed to extract output tensor: {e}"))?;

    let (out_w, out_h, out_rgb) = nchw_to_rgb(shape, data)?;
    let out_img = RgbImage::from_raw(out_w, out_h, out_rgb)
        .ok_or_else(|| "failed to assemble output image".to_string())?;
    out_img
        .save(&args.output)
        .map_err(|e| format!("failed to write {}: {e}", args.output.display()))?;

    println!(
        "ok in={in_w}x{in_h} out={out_w}x{out_h} infer={infer_secs:.2}s total={:.2}s",
        t0.elapsed().as_secs_f64()
    );
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("upscaler error: {msg}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_accepts_any_order_and_rejects_invalid() {
        let ok = parse_args([
            "upscaler", "--output", "out.png", "--model", "m.onnx", "--input", "in.jpg",
        ])
        .unwrap();
        assert_eq!(
            ok,
            Args {
                model: PathBuf::from("m.onnx"),
                input: PathBuf::from("in.jpg"),
                output: PathBuf::from("out.png"),
            }
        );

        assert!(parse_args(["upscaler", "--model", "m.onnx"]).is_err());
        assert!(parse_args(["upscaler", "--unknown", "x"]).is_err());
        assert!(parse_args(["upscaler", "--model", "", "--input", "a", "--output", "b"]).is_err());
    }

    #[test]
    fn resolve_dylib_prefers_env_then_exe_sibling() {
        let from_env = resolve_dylib_path(
            Some("  /opt/ort/libonnxruntime.so  "),
            Some(Path::new("/app/upscaler")),
        )
        .unwrap();
        assert_eq!(from_env, PathBuf::from("/opt/ort/libonnxruntime.so"));

        let from_exe = resolve_dylib_path(None, Some(Path::new("/app/upscaler"))).unwrap();
        assert_eq!(from_exe, PathBuf::from("/app/libonnxruntime.so"));

        let from_empty_env =
            resolve_dylib_path(Some("   "), Some(Path::new("/app/upscaler"))).unwrap();
        assert_eq!(from_empty_env, PathBuf::from("/app/libonnxruntime.so"));

        assert!(resolve_dylib_path(None, None).is_err());
    }

    #[test]
    fn rgb_nchw_roundtrip_and_clamping() {
        // 2x1 RGB: pixel0=(255, 0, 128), pixel1=(0, 255, 64)
        let rgb = vec![255, 0, 128, 0, 255, 64];
        let nchw = rgb_to_nchw(&rgb, 2, 1).unwrap();
        assert_eq!(nchw.len(), 6);
        assert!((nchw[0] - 1.0).abs() < 1e-6); // R0
        assert!((nchw[1] - 0.0).abs() < 1e-6); // R1
        assert!((nchw[2] - 0.0).abs() < 1e-6); // G0
        assert!((nchw[3] - 1.0).abs() < 1e-6); // G1
        assert!((nchw[4] - 128.0 / 255.0).abs() < 1e-6); // B0
        assert!((nchw[5] - 64.0 / 255.0).abs() < 1e-6); // B1

        let (w, h, out) = nchw_to_rgb(&[1, 3, 1, 2], &nchw).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(out, rgb);

        // Clamping: negative, >1, NaN
        let nasty = vec![-0.5, 1.5, f32::NAN, 0.5, 2.0, -1.0];
        let (_, _, clamped) = nchw_to_rgb(&[1, 3, 1, 2], &nasty).unwrap();
        assert_eq!(clamped, vec![0, 0, 255, 255, 128, 0]);

        // Bad shape rejected
        assert!(nchw_to_rgb(&[1, 4, 1, 1], &[0.0; 4]).is_err());
        assert!(nchw_to_rgb(&[1, 3, 2, 2], &[0.0; 3]).is_err());
    }
}
