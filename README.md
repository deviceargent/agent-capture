# agent-capture

Motor de captura de pantalla y ventanas 100% nativo en Rust para Windows, diseñado para agentes de IA. **Cero dependencias externas (sin `ffmpeg.exe`)**: captura por Windows Graphics Capture + Direct3D 11 y codificación H.264 por hardware con Media Foundation.

## Características

- **Captura directa desde VRAM** (WGC + D3D11): sin copias intermedias; el frame se drena de la cola para entregar siempre el más reciente (latencia mínima).
- **Codificación H.264 por hardware**: Intel Quick Sync, NVIDIA NVENC o AMD VCE vía `IMFSinkWriter` con `MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS`.
- **Modo daemon (`serve`)**: sesión WGC abierta una sola vez y snaps servidos por IPC TCP en loopback. Snap end-to-end de **~60–90 ms** vs ~2,3 s en frío (25–40x más rápido).
- **Detección de ventanas segura**: descarta tool windows, ventanas cloaked (escritorios virtuales / UWP suspendidos) y ventanas sin dimensiones reales.
- **Salida JSON en todos los comandos**: legible por agentes.

## Arquitectura

| Módulo | Rol |
|---|---|
| `src/windows_enum.rs` | Descubrimiento de `HWND`/`HMONITOR` con 7 filtros anti-basura; dimensiones reales vía `DWMWA_EXTENDED_FRAME_BOUNDS` |
| `src/d3d_wgc.rs` | Windows Graphics Capture + D3D11: pool de 2 texturas VRAM, drenaje de cola, textura staging cacheada, caché del último frame |
| `src/mf_encoder.rs` | `IMFSinkWriter` H.264 por hardware, entrada RGB32 bottom-up, timestamps en 100 ns |
| `src/serve.rs` | Daemon: sesión WGC persistente, protocolo de línea TCP en `127.0.0.1:47823` (`SNAP`/`STOP`) |
| `src/main.rs` | CLI y orquestación: `list`, `snap`, `serve`, `stop`, `stream` |

## Compilación

```bash
cargo build --release
```

Requiere Rust (toolchain MSVC) y Windows 10 2004+ (WGC).

## Uso

### 1. Listar ventanas y monitores capturables (JSON)

```bash
agent-capture list
```

### 2. Captura puntual (`snap`)

```bash
agent-capture snap [--hwnd <ID> | --monitor <ID>] --out frame.ppm
```

Si el daemon está corriendo, `snap` lo usa automáticamente (reporta `"source":"daemon"`); si no, captura en frío (`"source":"cold"`). El flag `cached` indica si se sirvió el último frame conocido (WGC no emite frame nuevo con pantalla quieta).

### 3. Daemon persistente (`serve` / `stop`)

```bash
agent-capture serve [--hwnd <ID> | --monitor <ID>]   # queda escuchando en 127.0.0.1:47823
agent-capture stop                                   # lo apaga limpiamente
```

El patrón recomendado para agentes: `serve` una vez al inicio de la sesión; cada "mirar la pantalla" cuesta ~90 ms en vez de 2,3 s. El socket es solo loopback, sin exposición externa.

### 4. Flujo continuo H.264 (`stream`)

```bash
agent-capture stream [--hwnd <ID> | --monitor <ID>] --fps 30 --seconds 10 --bitrate 2500000 --out out.mp4
```

Valores medidos en 1920×1080: 28+ fps reales con contenido en movimiento a ~35% de CPU; con pantalla estática el bitrate cae solo (WGC solo emite frames cuando algo cambia).

## Notas de diseño

- WGC solo entrega frames cuando el contenido cambia: en reposo el motor casi no trabaja. Es característica, no bug.
- `MFShutdown` se llama al finalizar la codificación: un archivo por proceso de `stream`.
- Dimensiones se recortan a pares para compatibilidad estricta H.264.

## Licencia

MIT