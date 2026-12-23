//! Modo daemon (`serve`): sesión WGC abierta una sola vez y snaps servidos
//! por IPC TCP en loopback. Protocolo de línea:
//!   cliente -> "SNAP\n"           (frame más reciente, fresco o cacheado)
//!            "INFO\n"             (metadatos JSON)
//!            "STOP\n"             (apagar daemon)
//!   daemon  -> header JSON + \n + bytes BGRA crudos (width*height*4)
//! Header: {"width":N,"height":N,"cached":bool,"ms":N}

use crate::d3d_wgc::{CaptureTarget, WgcSession};
use anyhow::{anyhow, Result};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Instant;

const PORT: u16 = 47823;

pub fn run(target: CaptureTarget) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", PORT))
        .map_err(|_| anyhow!("Puerto {} ocupado: ¿serve ya está corriendo?", PORT))?;

    println!(
        "{{\"status\":\"serving\",\"port\":{},\"target\":{{\"kind\":\"{}\",\"id\":{}}}}}",
        PORT,
        target.kind(),
        target.id()
    );

    let mut session = WgcSession::new(target)?;
    // Dejar llegar el primer frame antes de aceptar conexiones
    session.next_frame_opt(std::time::Duration::from_secs(2));

    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let stop = match handle_client(stream, &mut session) {
            Ok(stop) => stop,
            Err(e) => {
                eprintln!("{{\"error\":\"{}\"}}", e);
                false
            }
        };
        if stop {
            break;
        }
    }

    println!("{{\"status\":\"stopped\"}}");
    Ok(())
}

fn handle_client(stream: TcpStream, session: &mut WgcSession) -> Result<bool> {
    stream.set_nodelay(true)?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = BufWriter::new(stream);

    let mut cmd = String::new();
    reader.read_line(&mut cmd)?;

    match cmd.trim() {
        "STOP" => return Ok(true),
        "INFO" => {
            // No-op: el target se reportó al arrancar
        }
        _ => {}
    }

    let start = Instant::now();
    let timeout = if cmd.trim() == "SNAP" {
        std::time::Duration::from_millis(300)
    } else {
        std::time::Duration::from_millis(50)
    };

    let (frame, cached) = session
        .latest_frame(timeout)
        .ok_or_else(|| anyhow!("Sin frame disponible"))?;
    let ms = start.elapsed().as_millis() as u64;

    let header = format!(
        "{{\"width\":{},\"height\":{},\"cached\":{},\"ms\":{}}}\n",
        frame.width, frame.height, cached, ms
    );
    writer.write_all(header.as_bytes())?;
    writer.write_all(&frame.bgra)?;
    writer.flush()?;

    Ok(false)
}