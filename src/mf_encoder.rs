use anyhow::Result;
use std::path::Path;
use windows::core::{Interface, HSTRING};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFSample, IMFSinkWriter, MFCreateAttributes, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFCreateSinkWriterFromURL, MFMediaType_Video,
    MFStartup, MFShutdown, MFVideoFormat_H264, MFVideoFormat_RGB32,
    MFVideoInterlace_Progressive, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_VERSION,
};

/// Codificador H.264 acelerado por hardware (Intel QSV / NVIDIA NVENC / AMD VCE)
/// usando Windows Media Foundation sin depender de ffmpeg.exe.
pub struct HardwareH264Writer {
    writer: IMFSinkWriter,
    stream_index: u32,
    width: u32,
    height: u32,
    fps: u32,
    frame_duration_100ns: i64,
    frame_count: i64,
}

impl HardwareH264Writer {
    pub fn new(output_path: &Path, width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self> {
        unsafe {
            MFStartup(MF_VERSION, 0)?;

            // Habilitar transformaciones de hardware (Quick Sync, NVENC, AMF)
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.unwrap();
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;

            let url = HSTRING::from(output_path.to_string_lossy().as_ref());
            let writer = MFCreateSinkWriterFromURL(&url, None, &attrs)?;

            // Configurar stream de salida (H.264)
            let out_type = MFCreateMediaType()?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
            out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;

            let stream_index = writer.AddStream(&out_type)?;

            // Configurar stream de entrada (BGRA32 proveniente de WGC)
            let in_type = MFCreateMediaType()?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
            in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;

            writer.SetInputMediaType(stream_index, &in_type, None)?;
            writer.BeginWriting()?;

            Ok(Self {
                writer,
                stream_index,
                width,
                height,
                fps,
                frame_duration_100ns: 10_000_000 / fps as i64,
                frame_count: 0,
            })
        }
    }

    pub fn write_bgra_frame(&mut self, bgra: &[u8]) -> Result<()> {
        let expected_len = (self.width * self.height * 4) as usize;
        if bgra.len() < expected_len {
            anyhow::bail!("Buffer BGRA mas pequeno que las dimensiones configuradas");
        }

        unsafe {
            let buffer = MFCreateMemoryBuffer(expected_len as u32)?;
            let mut dst_ptr = std::ptr::null_mut();
            buffer.Lock(&mut dst_ptr, None, None)?;

            // Media Foundation espera orientacion bottom-up para RGB32 sin stride negativo
            let row_bytes = (self.width * 4) as usize;
            for y in 0..self.height as usize {
                let src_y = (self.height as usize - 1) - y;
                let src_row = &bgra[src_y * row_bytes..(src_y + 1) * row_bytes];
                std::ptr::copy_nonoverlapping(
                    src_row.as_ptr(),
                    dst_ptr.add(y * row_bytes),
                    row_bytes,
                );
            }

            buffer.Unlock()?;
            buffer.SetCurrentLength(expected_len as u32)?;

            let sample: IMFSample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.frame_count * self.frame_duration_100ns)?;
            sample.SetSampleDuration(self.frame_duration_100ns)?;

            self.writer.WriteSample(self.stream_index, &sample)?;
            self.frame_count += 1;
        }

        Ok(())
    }

    pub fn finish(self) -> Result<(i64)> {
        let count = self.frame_count;
        unsafe {
            self.writer.Finalize()?;
            MFShutdown()?;
        }
        Ok(count)
    }
}

#[inline]
fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}
