//! Frame metrics through ffmpeg, and the RGB to NV12 conversion loss.

use std::error::Error;
use std::path::Path;
use std::process::Command;

pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// Mean and 5th percentile of per-frame scores.
#[derive(Debug, Clone, Copy, Default)]
pub struct Score {
    pub mean: f64,
    pub p5: f64,
}

pub fn percentile(values: &mut [f64], p: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    values[((values.len() - 1) as f64 * p / 100.0).round() as usize]
}

fn score(values: &[f64]) -> Score {
    Score {
        mean: values.iter().sum::<f64>() / values.len() as f64,
        p5: percentile(&mut values.to_vec(), 5.0),
    }
}

/// The value after `key` on each line of a `psnr` or `ssim` stats file.
fn parse_stats(text: &str, key: &str) -> Vec<f64> {
    text.lines()
        .filter_map(|line| {
            let value = line.split_whitespace().find_map(|w| w.strip_prefix(key))?;
            // An identical frame scores "inf"; 60 dB is where libvmaf caps it too.
            value.parse::<f64>().ok().map(|v| v.min(60.0))
        })
        .collect()
}

/// The `vmaf` column of a libvmaf CSV log.
fn parse_vmaf(text: &str) -> Result<Vec<f64>> {
    let mut lines = text.lines();
    let column = lines
        .next()
        .and_then(|header| header.split(',').position(|h| h == "vmaf"))
        .ok_or("no vmaf column")?;
    Ok(lines
        .filter_map(|l| l.split(',').nth(column)?.parse().ok())
        .collect())
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Scores {
    pub vmaf: Score,
    pub psnr: Score,
    pub ssim: Score,
}

pub struct Compare<'a> {
    /// Holds both inputs; the logs go here too, so that no path needs escaping in the filter graph.
    pub dir: &'a Path,
    pub stream: &'a str,
    pub hevc: bool,
    /// Raw NV12.
    pub reference: &'a str,
    pub size: (u32, u32),
    pub fps: u32,
    pub frames: usize,
    /// Frames left out of the second set of scores.
    pub skip: usize,
    pub threads: usize,
}

/// Decodes the stream and compares it frame by frame with the reference: over the whole clip, and
/// past the first `skip` frames.
pub fn compare(c: &Compare) -> Result<[Scores; 2]> {
    let (name, fps) = (c.stream, c.fps.to_string());
    let prepare = format!("settb=1/{fps},setpts=N,format=yuv420p");
    let graph = format!(
        "[0:v]{prepare},split=3[d0][d1][d2];[1:v]{prepare},split=3[r0][r1][r2];\
         [d0][r0]psnr=stats_file={name}.psnr[o0];[d1][r1]ssim=stats_file={name}.ssim[o1];\
         [d2][r2]libvmaf=log_fmt=csv:log_path={name}.vmaf:n_threads={}[o2]",
        c.threads
    );
    let mut command = Command::new("ffmpeg");
    command.current_dir(c.dir).args(["-v", "error", "-nostdin"]);
    command.args(["-f", if c.hevc { "hevc" } else { "h264" }]);
    command.args(["-r", &fps, "-i", name]);
    command.args(["-f", "rawvideo", "-pix_fmt", "nv12"]);
    command.args(["-s", &format!("{}x{}", c.size.0, c.size.1)]);
    command.args(["-r", &fps, "-i", c.reference]);
    command.args(["-filter_complex", &graph]);
    for i in 0..3 {
        command.args(["-map", &format!("[o{i}]"), "-f", "null", "-"]);
    }
    let output = command.output()?;
    if !output.status.success() {
        return Err(format!("ffmpeg: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    let take = |extension: &str| -> Result<String> {
        let path = c.dir.join(format!("{name}.{extension}"));
        let text = std::fs::read_to_string(&path)?;
        std::fs::remove_file(path)?;
        Ok(text)
    };
    let psnr = parse_stats(&take("psnr")?, "psnr_y:");
    let ssim = parse_stats(&take("ssim")?, "Y:");
    let vmaf = parse_vmaf(&take("vmaf")?)?;
    for (values, what) in [(&psnr, "PSNR"), (&ssim, "SSIM"), (&vmaf, "VMAF")] {
        if values.len() != c.frames {
            let n = values.len();
            return Err(format!("{what}: {n} scores for {} frames", c.frames).into());
        }
    }
    Ok([0, c.skip.min(c.frames - 1)].map(|from| Scores {
        vmaf: score(&vmaf[from..]),
        psnr: score(&psnr[from..]),
        ssim: score(&ssim[from..]),
    }))
}

/// Whether this ffmpeg has the libvmaf filter.
pub fn has_vmaf() -> Result<bool> {
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-filters"])
        .output()?;
    Ok(String::from_utf8_lossy(&output.stdout).contains(" libvmaf "))
}

/// Squared error sums of a conversion against the source image.
#[derive(Debug, Clone, Copy, Default)]
pub struct Loss {
    pixels: u64,
    /// Source to the converter's NV12 and back to RGB.
    rgb: f64,
    /// Source to 8-bit 4:4:4 YCbCr and back: matrix and rounding alone.
    rgb_444: f64,
    /// The converter's luma against exact BT.709 luma.
    luma: f64,
    /// Pixels with a channel more than 32 levels off after NV12.
    visible: u64,
}

fn to_ycbcr(r: f32, g: f32, b: f32) -> [f32; 3] {
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    [
        16.0 + y * 219.0 / 255.0,
        128.0 + (b - y) / 1.8556 * 224.0 / 255.0,
        128.0 + (r - y) / 1.5748 * 224.0 / 255.0,
    ]
}

fn to_rgb(y: f32, cb: f32, cr: f32) -> [f32; 3] {
    let y = (y - 16.0) * 255.0 / 219.0;
    let (cb, cr) = ((cb - 128.0) * 255.0 / 224.0, (cr - 128.0) * 255.0 / 224.0);
    [
        y + 1.5748 * cr,
        y - 0.1873 * cb - 0.4681 * cr,
        y + 1.8556 * cb,
    ]
    .map(|v| v.round().clamp(0.0, 255.0))
}

impl Loss {
    /// Adds one image: `bgra` and the `nv12` made from it at the same size, BT.709 limited range
    /// with left-sited chroma, upsampled bilinearly as a browser would.
    pub fn add(&mut self, bgra: &[u8], nv12: &[u8], width: usize, height: usize) {
        let (luma, chroma) = nv12.split_at(width * height);
        for y in 0..height {
            // Chroma rows sit between luma rows.
            let cy = (y as f32 - 0.5) / 2.0;
            let y0 = cy.floor().max(0.0) as usize;
            let y1 = (y0 + 1).min(height / 2 - 1);
            let fy = (cy - y0 as f32).clamp(0.0, 1.0);
            for x in 0..width {
                let x0 = x / 2;
                let x1 = (x0 + 1).min(width / 2 - 1);
                let fx = if x % 2 == 0 { 0.0 } else { 0.5 };
                let plane = |k: usize| {
                    let at = |cx: usize, cy: usize| f32::from(chroma[cy * width + cx * 2 + k]);
                    (at(x0, y0) * (1.0 - fx) + at(x1, y0) * fx) * (1.0 - fy)
                        + (at(x0, y1) * (1.0 - fx) + at(x1, y1) * fx) * fy
                };
                let p = &bgra[(y * width + x) * 4..][..3];
                let source = [p[2], p[1], p[0]].map(f32::from);
                let ideal = to_ycbcr(source[0], source[1], source[2]);
                let out = to_rgb(f32::from(luma[y * width + x]), plane(0), plane(1));
                let out_444 = to_rgb(ideal[0].round(), ideal[1].round(), ideal[2].round());
                let mut worst = 0.0f32;
                for k in 0..3 {
                    self.rgb += f64::from((out[k] - source[k]).powi(2));
                    self.rgb_444 += f64::from((out_444[k] - source[k]).powi(2));
                    worst = worst.max((out[k] - source[k]).abs());
                }
                self.luma += f64::from((f32::from(luma[y * width + x]) - ideal[0]).powi(2));
                self.visible += u64::from(worst > 32.0);
            }
        }
        self.pixels += (width * height) as u64;
    }

    /// RGB PSNR through NV12, RGB PSNR through 4:4:4, the converter's luma PSNR, and the percent
    /// of pixels visibly off.
    pub fn summary(&self) -> [f64; 4] {
        let psnr = |sum: f64, n: u64| 10.0 * (255.0 * 255.0 / (sum / n as f64).max(1e-6)).log10();
        [
            psnr(self.rgb, self.pixels * 3),
            psnr(self.rgb_444, self.pixels * 3),
            psnr(self.luma, self.pixels),
            self.visible as f64 * 100.0 / self.pixels as f64,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn psnr_and_ssim_stats_lines() {
        let psnr = "n:1 mse_avg:0.83 mse_y:0.90 mse_u:0.70 mse_v:0.69 psnr_avg:48.92 \
                    psnr_y:48.59 psnr_u:49.68 psnr_v:49.72 \n\
                    n:2 mse_avg:0.00 mse_y:0.00 mse_u:0.00 mse_v:0.00 psnr_avg:inf psnr_y:inf \
                    psnr_u:inf psnr_v:inf \n";
        assert_eq!(parse_stats(psnr, "psnr_y:"), [48.59, 60.0]);
        let ssim = "n:1 Y:0.985012 U:0.991000 V:0.992000 All:0.987000 (18.860567)\n";
        assert_eq!(parse_stats(ssim, "Y:"), [0.985012]);
    }

    #[test]
    fn vmaf_csv_column() {
        let csv = "Frame,integer_adm2,integer_motion2,vmaf,\n0,0.99,0.0,95.25,\n1,0.98,2.5,93.5,\n";
        assert_eq!(parse_vmaf(csv).unwrap(), [95.25, 93.5]);
        assert!(parse_vmaf("Frame,psnr,\n0,40.0,\n").is_err());
    }

    #[test]
    fn grey_survives_the_conversion_maths() {
        let mut loss = Loss::default();
        let bgra = [128u8; 16];
        let y = to_ycbcr(128.0, 128.0, 128.0)[0].round() as u8;
        loss.add(&bgra, &[y, y, y, y, 128, 128], 2, 2);
        let [rgb, _, _, visible] = loss.summary();
        assert!(rgb > 45.0 && visible == 0.0, "{rgb} {visible}");
    }
}
