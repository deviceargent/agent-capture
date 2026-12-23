mod d3d_wgc;
mod mf_encoder;
mod serve;
mod windows_enum;

use anyhow::{anyhow, Result};
use d3d_wgc::{CaptureTarget, WgcSession};
use mf_encoder::HardwareH264Writer;
use serde::{Deserialize, Serialize};
use std::env;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};
use windows_enum::{enumerate_capturable_windows, enumerate_monitors};

#[derive(Serialize)]
struct DiscoveryOutput {
    monitors: Vec<windows_enum::MonitorTarget>,
    windows: Vec<windows_enum::WindowTarget>,
}

fn main() -> Result<()> {
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }

    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        print_usage();
        return Ok(());
    }

    match args[1].as_str() {
        "list" => {
            let output = DiscoveryOutput {
                monitors: enumerate_monitors()?,
                windows: enumerate_capturable_windows()?,
            };
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        "snap" => {
            // Modo bajo consumo: intenta el daemon (serve) primero; si no
            // está corriendo, captura en frío como siempre.
            let target = parse_target(&args[2..])?;
            let out_path = parse_flag(&args[2..], "--out").unwrap_or_else(|| "frame.ppm".into());
            let (width, height, bgra, cached, via_daemon) = match snap_via_daemon() {
                Some(res) => {
                    let (w, h, b, c) = res?;
                    (w, h, b, c, true)
                }
                None => {
                    let mut session = WgcSession::new(target)?;
                    let frame = session.next_frame(Duration::from_secs(2))?;
                    (frame.width, frame.height, frame.bgra, false, false)
                }
            };
            save_ppm(&out_path, width, height, &bgra)?;
            println!(
                "{{\"status\":\"ok\",\"width\":{},\"height\":{},\"cached\":{},\"source\":\"{}\",\"file\":\"{}\"}}",
                width,
                height,
                cached,
                if via_daemon { "daemon" } else { "cold" },
                out_path
            );
        }
        "serve" => {
            let target = parse_target(&args[2..])?;
            serve::run(target)?;
        }
        "stop" => {
            return daemon_stop();
        }
        "stream" => {
            // Modo flujo continuo: graba H.264 acelerado por hardware sin FFmpeg
            let target = parse_target(&args[2..])?;
            let out_path = PathBuf::from(
                parse_flag(&args[2..], "--out").unwrap_or_else(|| "agent_stream.mp4".into()),
            );
            let fps: u32 = parse_flag(&args[2..], "--fps")
                .and_then(|v| v.parse().ok())
                .unwrap_or(30);
            let seconds: u64 = parse_flag(&args[2..], "--seconds")
                .and_then(|v| v.parse().ok())
                .unwrap_or(10);
            let bitrate: u32 = parse_flag(&args[2..], "--bitrate")
                .and_then(|v| v.parse().ok())
                .unwrap_or(2_500_000);

            let mut session = WgcSession::new(target)?;
            let first = session.next_frame(Duration::from_secs(2))?;

            // Asegurar dimensiones pares para compatibilidad estricta H.264
            let enc_w = first.width & !1;
            let enc_h = first.height & !1;

            let mut encoder = HardwareH264Writer::new(&out_path, enc_w, enc_h, fps, bitrate)?;
            let cropped = crop_even(&first.bgra, first.width, first.height, enc_w, enc_h);
            encoder.write_bgra_frame(&cropped)?;

            let running = Arc::new(AtomicBool::new(true));
            let frame_interval = Duration::from_secs_f64(1.0 / fps as f64);
            let deadline = Instant::now() + Duration::from_secs(seconds);

            while running.load(Ordering::SeqCst) && Instant::now() < deadline {
                let tick = Instant::now();
                if let Ok(frame) = session.next_frame(frame_interval) {
                    if frame.width >= enc_w && frame.height >= enc_h {
                        let buf = crop_even(&frame.bgra, frame.width, frame.height, enc_w, enc_h);
                        encoder.write_bgra_frame(&buf)?;
                    }
                }
                let elapsed = tick.elapsed();
                if elapsed < frame_interval {
                    std::thread::sleep(frame_interval - elapsed);
                }
            }

            let frames_out = encoder.finish()?;
            println!(
                "{{\"status\":\"completed\",\"width\":{},\"height\":{},\"fps\":{},\"frames\":{},\"file\":\"{}\"}}",
                enc_w,
                enc_h,
                fps,
                frames_out,
                out_path.display()
            );
        }
        _ => print_usage(),
    }

    Ok(())
}

fn parse_target(args: &[String]) -> Result<CaptureTarget> {
    if let Some(hwnd_str) = parse_flag(args, "--hwnd") {
        let hwnd: isize = hwnd_str
            .parse()
            .map_err(|_| anyhow!("--hwnd debe ser un entero valido"))?;
        return Ok(CaptureTarget::Window(hwnd));
    }
    if let Some(hmon_str) = parse_flag(args, "--monitor") {
        let hmon: isize = hmon_str
            .parse()
            .map_err(|_| anyhow!("--monitor debe ser un entero valido"))?;
        return Ok(CaptureTarget::Monitor(hmon));
    }
    // Por defecto toma el monitor primario
    let monitors = enumerate_monitors()?;
    let primary = monitors
        .into_iter()
        .find(|m| m.primary)
        .ok_or_else(|| anyhow!("No se encontro monitor primario"))?;
    Ok(CaptureTarget::Monitor(primary.hmonitor))
}

fn parse_flag(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].clone())
}

const DAEMON_PORT: u16 = 47823;

/// Intenta pedir un frame al daemon `serve` si está escuchando.
/// None = daemon no disponible (el llamador hace captura en frío).
fn snap_via_daemon() -> Option<Result<(u32, u32, Vec<u8>, bool)>> {
    use std::io::{BufRead, Read, Write};
    use std::net::TcpStream;
    use std::time::Duration as StdDuration;

    let mut stream = TcpStream::connect(("127.0.0.1", DAEMON_PORT)).ok()?;
    stream
        .set_read_timeout(Some(StdDuration::from_secs(3)))
        .ok()?;

    // Pedir el frame al daemon: si no está escuchando, connect falla y None
    // deja que el llamador capture en frío.
    stream.write_all(b"SNAP\n").ok()?;

    let mut header = String::new();
    std::io::BufReader::new(&stream).read_line(&mut header).ok()?;

    #[derive(Deserialize)]
    struct FrameHeader {
        width: u32,
        height: u32,
        cached: bool,
    }
    let hdr: FrameHeader = serde_json::from_str(header.trim()).ok()?;

    let mut bgra = vec![0u8; (hdr.width * hdr.height * 4) as usize];
    stream.read_exact(&mut bgra).ok()?;

    Some(Ok((hdr.width, hdr.height, bgra, hdr.cached)))
}

/// Pide al daemon que se apague (comando STOP).
fn daemon_stop() -> Result<()> {
    use std::io::Write;
    use std::net::TcpStream;

    match TcpStream::connect(("127.0.0.1", DAEMON_PORT)) {
        Ok(mut stream) => {
            stream.write_all(b"STOP\n")?;
            println!("{{\"status\":\"stopped\"}}");
        }
        Err(_) => println!("{{\"status\":\"not_running\"}}"),
    }
    Ok(())
}

fn crop_even(bgra: &[u8], src_w: u32, _src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    if src_w == dst_w {
        return bgra[..(dst_w * dst_h * 4) as usize].to_vec();
    }
    let mut out = vec![0u8; (dst_w * dst_h * 4) as usize];
    let src_stride = (src_w * 4) as usize;
    let dst_stride = (dst_w * 4) as usize;
    for y in 0..dst_h as usize {
        let s = &bgra[y * src_stride..y * src_stride + dst_stride];
        let d = &mut out[y * dst_stride..(y + 1) * dst_stride];
        d.copy_from_slice(s);
    }
    out
}

fn save_ppm(path: &str, width: u32, height: u32, bgra: &[u8]) -> Result<()> {
    let mut file = File::create(path)?;
    write!(file, "P6\n{} {}\n255\n", width, height)?;
    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    for px in bgra.chunks_exact(4) {
        rgb.push(px[2]); // R
        rgb.push(px[1]); // G
        rgb.push(px[0]); // B
    }
    file.write_all(&rgb)?;
    Ok(())
}

fn print_usage() {
    eprintln!("Uso de agent-capture (100% nativo Windows, sin FFmpeg):");
    eprintln!("  agent-capture list");
    eprintln!("  agent-capture snap [--hwnd <ID> | --monitor <ID>] --out frame.ppm");
    eprintln!("  agent-capture serve [--hwnd <ID> | --monitor <ID>]  (daemon WGC en loopback:47823)");
    eprintln!("  agent-capture stop");
    eprintln!("  agent-capture stream [--hwnd <ID> | --monitor <ID>] --fps 30 --seconds 10 --out out.mp4");
}
