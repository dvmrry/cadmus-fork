use super::blit::{ChannelOrder, Surface, contrast_curve, is_colored};
use super::hwtcon::{self, TurnTracker};
use super::image::Pixmap;
use super::linuxfb_sys::*;
use super::mxcfb_sys::*;
use super::tiles::ColorTiles;
use super::transform::*;
use super::{Framebuffer, Settle, UpdateMode};
use crate::color::Color;
use crate::device::linux::sys::{fb_fix_screeninfo, fb_var_screeninfo};
use crate::geom::{Point, Rectangle};
use anyhow::{Context, Error};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::ops::Drop;
#[cfg(feature = "bench")]
use std::os::raw::c_int;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::ptr;
use std::slice;
use std::sync::Arc;
use tracing::{error, info};

impl From<Rectangle> for mxcfb_rect {
    fn from(rect: Rectangle) -> mxcfb_rect {
        mxcfb_rect {
            top: rect.min.y as u32,
            left: rect.min.x as u32,
            width: rect.width(),
            height: rect.height(),
        }
    }
}

impl From<Rectangle> for hwtcon_rect {
    fn from(rect: Rectangle) -> hwtcon_rect {
        hwtcon_rect {
            top: rect.min.y as u32,
            left: rect.min.x as u32,
            width: rect.width(),
            height: rect.height(),
        }
    }
}

type SetPixelRgb = fn(&mut KoboFramebuffer1, u32, u32, [u8; 3]);
type GetPixelRgb = fn(&KoboFramebuffer1, u32, u32) -> [u8; 3];
type AsRgb = fn(&KoboFramebuffer1) -> Vec<u8>;

pub struct KoboFramebuffer1 {
    file: Arc<File>,
    frame: *mut libc::c_void,
    frame_size: libc::size_t,
    token: u32,
    flags: u32,
    monochrome: bool,
    dithered: bool,
    inverted: bool,
    transform: ColorTransform,
    set_pixel_rgb: SetPixelRgb,
    get_pixel_rgb: GetPixelRgb,
    as_rgb: AsRgb,
    red_index: usize,
    green_index: usize,
    blue_index: usize,
    bytes_per_pixel: u8,
    var_info: fb_var_screeninfo,
    fix_info: fb_fix_screeninfo,
    mark: u8,
    color_samples: usize,
    model: crate::device::kobo::Model,
    tiles: ColorTiles,
    turns: TurnTracker,
}

unsafe impl Send for KoboFramebuffer1 {}

impl KoboFramebuffer1 {
    pub fn new<P: AsRef<Path>>(
        path: P,
        mark: u8,
        color_samples: usize,
        model: crate::device::kobo::Model,
    ) -> Result<KoboFramebuffer1, Error> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| {
                format!("can't open framebuffer device {}", path.as_ref().display())
            })?;

        let var_info = var_screen_info(&file)?;
        let fix_info = fix_screen_info(&file)?;

        assert_eq!(var_info.bits_per_pixel % 8, 0);

        let bytes_per_pixel = var_info.bits_per_pixel / 8;
        let frame_size = (var_info.yres * fix_info.line_length) as libc::size_t;

        let frame = unsafe {
            libc::mmap(
                ptr::null_mut(),
                fix_info.smem_len as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };

        if frame == libc::MAP_FAILED {
            Err(Error::from(io::Error::last_os_error()).context("can't map memory"))
        } else {
            let (set_pixel_rgb, get_pixel_rgb, as_rgb): (SetPixelRgb, GetPixelRgb, AsRgb) =
                if var_info.bits_per_pixel > 16 {
                    (set_pixel_rgb_32, get_pixel_rgb_32, as_rgb_32)
                } else if var_info.bits_per_pixel > 8 {
                    (set_pixel_rgb_16, get_pixel_rgb_16, as_rgb_16)
                } else {
                    (set_pixel_rgb_8, get_pixel_rgb_8, as_rgb_8)
                };
            let red_index = if var_info.red.offset > 0 { 2 } else { 0 };
            Ok(KoboFramebuffer1 {
                file: Arc::new(file),
                frame,
                frame_size,
                token: 1,
                flags: 0,
                monochrome: false,
                dithered: false,
                inverted: false,
                transform: transform_identity,
                set_pixel_rgb,
                get_pixel_rgb,
                as_rgb,
                red_index,
                green_index: 1,
                blue_index: 2 - red_index,
                bytes_per_pixel: bytes_per_pixel as u8,
                var_info,
                fix_info,
                mark,
                color_samples,
                model,
                tiles: ColorTiles::new(var_info.xres, var_info.yres),
                turns: TurnTracker::default(),
            })
        }
    }

    /// Builds a 32-bit framebuffer over anonymous memory, for tests and benchmarks.
    ///
    /// Drawing runs the same code as on the panel. Updates fail, because no
    /// driver is attached.
    #[cfg(any(test, feature = "bench"))]
    pub fn in_memory(
        width: u32,
        height: u32,
        mark: u8,
        color_samples: usize,
    ) -> Result<KoboFramebuffer1, Error> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/null")?;
        let mut var_info = fb_var_screeninfo {
            xres: width,
            yres: height,
            xres_virtual: width,
            yres_virtual: height,
            bits_per_pixel: 32,
            ..Default::default()
        };
        var_info.red.offset = 16;
        let fix_info = fb_fix_screeninfo {
            line_length: 4 * width,
            smem_len: 4 * width * height,
            ..Default::default()
        };
        let frame_size = fix_info.smem_len as libc::size_t;
        let frame = unsafe {
            libc::mmap(
                ptr::null_mut(),
                frame_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if frame == libc::MAP_FAILED {
            return Err(Error::from(io::Error::last_os_error()).context("can't map memory"));
        }
        Ok(KoboFramebuffer1 {
            file: Arc::new(file),
            frame,
            frame_size,
            token: 1,
            flags: 0,
            monochrome: false,
            dithered: false,
            inverted: false,
            transform: transform_identity,
            set_pixel_rgb: set_pixel_rgb_32,
            get_pixel_rgb: get_pixel_rgb_32,
            as_rgb: as_rgb_32,
            red_index: 2,
            green_index: 1,
            blue_index: 0,
            bytes_per_pixel: 4,
            var_info,
            fix_info,
            mark,
            color_samples,
            model: crate::device::kobo::Model::LibraColour,
            tiles: ColorTiles::new(width, height),
            turns: TurnTracker::default(),
        })
    }

    /// Seeds the next update marker with a per-invocation baseline for benchmarks.
    ///
    /// Using a fresh baseline keeps markers from earlier runs or other writers
    /// from colliding with the records produced by the current benchmark run.
    #[cfg(feature = "bench")]
    pub fn set_next_marker(&mut self, token: u32) {
        self.token = token;
    }

    fn as_bytes(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.frame as *const u8, self.frame_size) }
    }

    /// Chooses the update and waveform modes for the `mxcfb` drivers.
    fn mxcfb_modes(
        &self,
        mode: UpdateMode,
        flags: &mut u32,
        monochrome: &mut bool,
        dithered: &mut bool,
    ) -> (u32, u32) {
        let mark = self.mark;
        let (update_mode, mut waveform_mode) = match mode {
            UpdateMode::Gui => (UPDATE_MODE_PARTIAL, WAVEFORM_MODE_AUTO),
            UpdateMode::Partial | UpdateMode::Turn => {
                if mark >= 7 {
                    (UPDATE_MODE_PARTIAL, NTX_WFM_MODE_GLR16)
                } else if self.model == crate::device::kobo::Model::Aura {
                    *flags |= EPDC_FLAG_USE_AAD;
                    (UPDATE_MODE_FULL, NTX_WFM_MODE_GLD16)
                } else {
                    (UPDATE_MODE_PARTIAL, WAVEFORM_MODE_AUTO)
                }
            }
            UpdateMode::Full => {
                *monochrome = false;
                (UPDATE_MODE_FULL, NTX_WFM_MODE_GC16)
            }
            UpdateMode::Fast => (UPDATE_MODE_PARTIAL, NTX_WFM_MODE_A2),
            UpdateMode::FastMono => {
                *flags |= EPDC_FLAG_FORCE_MONOCHROME;
                (UPDATE_MODE_PARTIAL, NTX_WFM_MODE_A2)
            }
        };

        if *monochrome {
            if mark >= 7 {
                if waveform_mode != NTX_WFM_MODE_A2 {
                    waveform_mode = NTX_WFM_MODE_DU;
                    *dithered = true;
                }
            } else {
                waveform_mode = NTX_WFM_MODE_A2;
            }
        }

        if self.inverted && mark >= 9 {
            if waveform_mode == NTX_WFM_MODE_GLR16 {
                waveform_mode = NTX_WFM_MODE_GLKW16;
            } else if waveform_mode == NTX_WFM_MODE_GC16 {
                waveform_mode = NTX_WFM_MODE_GCK16;
            }
        }

        (update_mode, waveform_mode)
    }

    /// Returns the framebuffer as rows of 32-bit pixels.
    ///
    /// `None` means that pixels have to be written one by one, because of their
    /// depth or because each one goes through a position-dependent transform.
    fn surface(&mut self) -> Option<Surface<'_>> {
        if self.bytes_per_pixel != 4 || (self.mark < 7 && self.dithered) {
            return None;
        }
        let (width, height) = self.dims();
        let stride = self.fix_info.line_length as usize / 4;
        let start = self.var_info.yoffset as usize * stride + self.var_info.xoffset as usize;
        let end = start + (height as usize - 1) * stride + width as usize;
        if end * 4 > self.fix_info.smem_len as usize {
            return None;
        }
        // The mapping is page-aligned, `smem_len` bytes long and only borrowed
        // through `self`; the range was checked above.
        let pixels =
            unsafe { slice::from_raw_parts_mut((self.frame as *mut u32).add(start), end - start) };
        let order = if self.red_index == 2 {
            ChannelOrder::Bgr
        } else {
            ChannelOrder::Rgb
        };
        Some(Surface::new(
            pixels,
            stride,
            (width, height),
            order,
            &mut self.tiles,
        ))
    }

    /// Forgets what is on screen, after something else may have drawn on it.
    fn reset_content_tracking(&mut self) {
        self.tiles = ColorTiles::new(self.var_info.xres, self.var_info.yres);
        self.turns = TurnTracker::default();
    }

    fn write_pixel(&mut self, x: u32, y: u32, color: Color) {
        let rgb = color.rgb();
        if is_colored(rgb) {
            self.tiles.mark(x, y);
        }
        (self.set_pixel_rgb)(self, x, y, rgb);
    }

    fn refresh_var_info(&mut self) -> Result<(), Error> {
        self.var_info = var_screen_info(&self.file)?;
        self.reset_content_tracking();
        Ok(())
    }
}

#[async_trait::async_trait(?Send)]
impl Framebuffer for KoboFramebuffer1 {
    fn set_pixel(&mut self, x: u32, y: u32, color: Color) {
        let c = (self.transform)(x, y, color);
        self.write_pixel(x, y, c);
    }

    fn set_blended_pixel(&mut self, x: u32, y: u32, color: Color, alpha: f32) {
        if alpha >= 1.0 {
            self.set_pixel(x, y, color);
            return;
        }
        let background = Color::from_rgb(&(self.get_pixel_rgb)(self, x, y));
        let interp = background.lerp(color, alpha);
        let c = (self.transform)(x, y, interp);
        self.write_pixel(x, y, c);
    }

    fn draw_rectangle(&mut self, rect: &Rectangle, color: Color) {
        if let Some(mut surface) = self.surface() {
            surface.fill(rect, color);
            return;
        }
        for y in rect.min.y..rect.max.y {
            for x in rect.min.x..rect.max.x {
                self.set_pixel(x as u32, y as u32, color);
            }
        }
    }

    fn draw_pixmap(&mut self, pixmap: &Pixmap, pt: Point) {
        self.draw_framed_pixmap(pixmap, &pixmap.rect(), pt);
    }

    fn draw_framed_pixmap(&mut self, pixmap: &Pixmap, rect: &Rectangle, pt: Point) {
        self.draw_framed_pixmap_contrast(pixmap, rect, pt, 1.0, 0.0);
    }

    fn draw_framed_pixmap_contrast(
        &mut self,
        pixmap: &Pixmap,
        rect: &Rectangle,
        pt: Point,
        exponent: f32,
        gray: f32,
    ) {
        let curve = contrast_curve(exponent, gray);
        if let Some(mut surface) = self.surface() {
            surface.copy(pixmap, rect, pt, curve.as_ref());
            return;
        }
        for y in rect.min.y..rect.max.y {
            for x in rect.min.x..rect.max.x {
                let px = x - rect.min.x + pt.x;
                let py = y - rect.min.y + pt.y;
                let mut color = pixmap.get_pixel(x as u32, y as u32);
                if let Some(curve) = &curve {
                    color = color.apply(|component| curve[component as usize]);
                }
                self.set_pixel(px as u32, py as u32, color);
            }
        }
    }

    fn draw_mask(
        &mut self,
        coverage: &[u8],
        pitch: usize,
        dims: (u32, u32),
        position: Point,
        color: Color,
    ) {
        if let Some(mut surface) = self.surface() {
            surface.draw_mask(coverage, pitch, dims, position, color);
            return;
        }
        for y in 0..dims.1 {
            let row = &coverage[y as usize * pitch..][..dims.0 as usize];
            for (x, &level) in row.iter().enumerate() {
                if level > 0 {
                    let pt = position + pt!(x as i32, y as i32);
                    self.set_blended_pixel(pt.x as u32, pt.y as u32, color, level as f32 / 255.0);
                }
            }
        }
    }

    fn invert_region(&mut self, rect: &Rectangle) {
        if let Some(mut surface) = self.surface() {
            surface.invert(rect);
            return;
        }
        for y in rect.min.y..rect.max.y {
            for x in rect.min.x..rect.max.x {
                let rgb = (self.get_pixel_rgb)(self, x as u32, y as u32);
                let color = [255 - rgb[0], 255 - rgb[1], 255 - rgb[2]];
                (self.set_pixel_rgb)(self, x as u32, y as u32, color);
            }
        }
    }

    fn shift_region(&mut self, rect: &Rectangle, drift: u8) {
        if let Some(mut surface) = self.surface() {
            surface.darken(rect, drift);
            return;
        }
        for y in rect.min.y..rect.max.y {
            for x in rect.min.x..rect.max.x {
                let rgb = (self.get_pixel_rgb)(self, x as u32, y as u32);
                let color = [
                    rgb[0].saturating_sub(drift),
                    rgb[1].saturating_sub(drift),
                    rgb[2].saturating_sub(drift),
                ];
                (self.set_pixel_rgb)(self, x as u32, y as u32, color);
            }
        }
    }

    // Tell the driver that the screen needs to be redrawn.
    fn update(&mut self, rect: &Rectangle, mode: UpdateMode) -> Result<u32, Error> {
        let update_marker = self.token;
        let mark = self.mark;
        let mode = if self.inverted && mode == UpdateMode::Turn {
            UpdateMode::Partial
        } else {
            mode
        };
        let mut flags = self.flags;
        let mut monochrome = self.monochrome;
        let mut dithered = self.dithered;

        let result = if mark >= 11 {
            let plan = hwtcon::plan(
                mode,
                hwtcon::Conditions {
                    color_panel: mark >= 12 && self.color_samples > 1,
                    color_content: self.tiles.any(rect),
                    dithered,
                    monochrome,
                    inverted: self.inverted,
                    bilevel: self.turns.is_bilevel(rect),
                },
            );
            let update_data = hwtcon_update_data {
                update_region: (*rect).into(),
                waveform_mode: plan.waveform_mode,
                update_mode: plan.update_mode,
                update_marker,
                flags: plan.flags,
                dither_mode: plan.dither_mode as libc::c_int,
            };
            unsafe { send_update_v3(self.file.as_raw_fd(), &update_data) }
        } else if mark >= 7 {
            let (update_mode, waveform_mode) =
                self.mxcfb_modes(mode, &mut flags, &mut monochrome, &mut dithered);
            let mut quant_bit = 0;
            let mut dither_mode = EPDC_FLAG_USE_DITHERING_PASSTHROUGH as libc::c_int;

            if dithered {
                if monochrome {
                    flags |= EPDC_FLAG_USE_DITHERING_Y1;
                } else if mode == UpdateMode::Partial || mode == UpdateMode::Full {
                    dither_mode = EPDC_FLAG_USE_DITHERING_ORDERED as libc::c_int;
                    quant_bit = 7;
                }
            }

            let update_data = mxcfb_update_data {
                update_region: (*rect).into(),
                waveform_mode,
                update_mode,
                update_marker,
                temp: TEMP_USE_AMBIENT,
                flags,
                dither_mode,
                quant_bit,
                alt_buffer_data: mxcfb_alt_buffer_data::default(),
            };
            unsafe { send_update_v2(self.file.as_raw_fd(), &update_data) }
        } else {
            let (update_mode, waveform_mode) =
                self.mxcfb_modes(mode, &mut flags, &mut monochrome, &mut dithered);
            if monochrome && !dithered {
                flags |= EPDC_FLAG_FORCE_MONOCHROME;
            }

            let update_data = mxcfb_update_data_v1_ntx {
                update_region: (*rect).into(),
                waveform_mode,
                update_mode,
                update_marker,
                temp: TEMP_USE_AMBIENT,
                flags,
                alt_buffer_data: mxcfb_alt_buffer_data_ntx::default(),
            };
            unsafe { send_update_v1(self.file.as_raw_fd(), &update_data) }
        };

        match result {
            Err(e) => Err(Error::from(e).context("can't send framebuffer update")),
            _ => {
                if mark >= 11 {
                    self.turns.record(rect, mode);
                }
                self.token = self.token.wrapping_add(1);
                Ok(update_marker)
            }
        }
    }

    /// Waits for a specific update to complete on a shared driver handle.
    async fn wait(&self, token: u32) -> Result<i32, Error> {
        let file = Arc::clone(&self.file);
        let mark = self.mark;
        crate::runtime::spawn_blocking(move || {
            let result = if mark >= 7 {
                let mut marker_data = mxcfb_update_marker_data {
                    update_marker: token,
                    collision_test: 0,
                };
                unsafe { wait_for_update_v2(file.as_raw_fd(), &mut marker_data) }
            } else {
                unsafe { wait_for_update_v1(file.as_raw_fd(), &token) }
            };
            result.context("can't wait for framebuffer update")
        })
        .await
        .map_err(Error::new)?
    }

    /// Submits a hwtcon update with caller-chosen waveform, dither mode and flags.
    #[cfg(feature = "bench")]
    fn send_update_raw(
        &mut self,
        rect: &Rectangle,
        waveform: u32,
        dither: u32,
        flags: u32,
    ) -> Result<u32, Error> {
        let mark = self.mark;
        if mark < 11 {
            return Err(anyhow::anyhow!(
                "raw hwtcon updates need mark 11 or newer, device is mark {mark}"
            ));
        }
        let update_marker = self.token;
        let update_mode = match waveform {
            NTX_WFM_MODE_GC16 | HWTCON_WAVEFORM_MODE_GCC16 => UPDATE_MODE_FULL,
            _ => UPDATE_MODE_PARTIAL,
        };
        let update_data = hwtcon_update_data {
            update_region: (*rect).into(),
            waveform_mode: waveform,
            update_mode,
            update_marker,
            flags,
            dither_mode: c_int::try_from(dither).context("dithering mode exceeds c_int range")?,
        };
        let result = unsafe { send_update_v3(self.file.as_raw_fd(), &update_data) };
        result.context("can't send raw framebuffer update")?;
        self.token = self.token.wrapping_add(1);
        Ok(update_marker)
    }

    /// Waits until the hwtcon driver has accepted the update identified by `token`.
    #[cfg(feature = "bench")]
    async fn wait_for_submission(&self, token: u32) -> Result<(), Error> {
        let mark = self.mark;
        if mark < 11 {
            return Err(anyhow::anyhow!(
                "update submission tracking needs mark 11 or newer, device is mark {mark}"
            ));
        }
        let file = Arc::clone(&self.file);
        crate::runtime::spawn_blocking(move || {
            let result = unsafe { wait_for_update_submission(file.as_raw_fd(), &token) };
            result.context("can't wait for framebuffer update submission")?;
            Ok(())
        })
        .await
        .map_err(Error::new)?
    }

    #[cfg(feature = "bench")]
    fn bits_per_pixel(&self) -> u32 {
        self.var_info.bits_per_pixel
    }

    fn settle(&self) -> Option<Settle> {
        self.turns.settle()
    }

    fn save(&self, path: &str) -> Result<(), Error> {
        let (width, height) = self.dims();
        let file =
            File::create(path).with_context(|| format!("can't create output file {}", path))?;
        let mut encoder = png::Encoder::new(file, width, height);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_color(png::ColorType::Rgb);
        let mut writer = encoder
            .write_header()
            .with_context(|| format!("can't write PNG header for {}", path))?;
        writer
            .write_image_data(&(self.as_rgb)(self))
            .with_context(|| format!("can't write PNG data to {}", path))?;
        Ok(())
    }

    #[inline]
    fn rotation(&self) -> i8 {
        self.var_info.rotate as i8
    }

    fn refresh_from_kernel(&mut self) {
        if let Err(error) = self.refresh_var_info() {
            error!(error = %error, "failed to refresh KoboFramebuffer1 from kernel");
        }
    }

    fn set_rotation(&mut self, n: i8) -> Result<(u32, u32), Error> {
        self.var_info = var_screen_info(&self.file)?;
        let read_rotation = self.rotation();

        // On the Aura H₂O, the first ioctl call will succeed but have no effect,
        // if (n - m).abs() % 2 == 1, where m is the previously written value.
        // In order for the call to have an effect, we need to write an intermediate
        // value: (n+1)%4.
        for (i, v) in [n, (n + 1) % 4, n].iter().enumerate() {
            self.var_info.rotate = *v as u32;

            let result =
                unsafe { write_variable_screen_info(self.file.as_raw_fd(), &self.var_info) };

            if let Err(e) = result {
                return Err(Error::from(e).context("can't set variable screen info"));
            }

            self.var_info = var_screen_info(&self.file)?;

            // If the first call changed the rotation value, we can exit the loop.
            if i == 0 && read_rotation != self.rotation() {
                break;
            }
        }

        self.fix_info = fix_screen_info(&self.file)?;
        self.reset_content_tracking();
        self.frame_size = (self.var_info.yres * self.fix_info.line_length) as libc::size_t;

        info!(
            "Framebuffer rotation: {} -> {}.",
            read_rotation,
            self.rotation()
        );

        Ok((self.var_info.xres, self.var_info.yres))
    }

    fn set_inverted(&mut self, enable: bool) {
        if self.inverted == enable {
            return;
        }
        self.inverted = enable;
        if self.mark < 11 {
            if enable {
                self.flags |= EPDC_FLAG_ENABLE_INVERSION;
            } else {
                self.flags &= !EPDC_FLAG_ENABLE_INVERSION;
            }
        } else {
            OpenOptions::new()
                .read(false)
                .write(true)
                .open("/proc/hwtcon/cmd")
                .and_then(|mut file| {
                    file.write_all(if enable {
                        b"night_mode 4"
                    } else {
                        b"night_mode 0"
                    })
                })
                .map_err(|e| error!("Failed to invert colors: {:#?}", e))
                .ok();
        }
    }

    fn inverted(&self) -> bool {
        self.inverted
    }

    fn set_monochrome(&mut self, enable: bool) {
        self.monochrome = enable;
    }

    fn monochrome(&self) -> bool {
        self.monochrome
    }

    fn set_dithered(&mut self, enable: bool) {
        if enable == self.dithered {
            return;
        }

        self.dithered = enable;

        if self.mark < 7 {
            if enable {
                self.transform = transform_dither_g16;
            } else {
                self.transform = transform_identity;
            }
        }
    }

    fn dithered(&self) -> bool {
        self.dithered
    }

    fn width(&self) -> u32 {
        self.var_info.xres
    }

    fn height(&self) -> u32 {
        self.var_info.yres
    }
}

impl Drop for KoboFramebuffer1 {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.frame, self.fix_info.smem_len as usize);
        }
    }
}

fn set_pixel_rgb_8(fb: &mut KoboFramebuffer1, x: u32, y: u32, rgb: [u8; 3]) {
    let addr = (fb.var_info.xoffset as isize + x as isize) * (fb.bytes_per_pixel as isize)
        + (fb.var_info.yoffset as isize + y as isize) * (fb.fix_info.line_length as isize);

    debug_assert!(addr < fb.frame_size as isize);

    unsafe {
        let spot = fb.frame.offset(addr) as *mut u8;
        *spot = rgb[0];
    }
}

fn set_pixel_rgb_16(fb: &mut KoboFramebuffer1, x: u32, y: u32, rgb: [u8; 3]) {
    let addr = (fb.var_info.xoffset as isize + x as isize) * (fb.bytes_per_pixel as isize)
        + (fb.var_info.yoffset as isize + y as isize) * (fb.fix_info.line_length as isize);

    debug_assert!(addr < fb.frame_size as isize);

    unsafe {
        let spot = fb.frame.offset(addr) as *mut u8;
        *spot.offset(0) = rgb[2] >> 3 | (rgb[1] & 0b0001_1100) << 3;
        *spot.offset(1) = (rgb[0] & 0b1111_1000) | rgb[1] >> 5;
    }
}

fn set_pixel_rgb_32(fb: &mut KoboFramebuffer1, x: u32, y: u32, rgb: [u8; 3]) {
    let addr = (fb.var_info.xoffset as isize + x as isize) * (fb.bytes_per_pixel as isize)
        + (fb.var_info.yoffset as isize + y as isize) * (fb.fix_info.line_length as isize);

    debug_assert!(addr < fb.frame_size as isize);

    unsafe {
        let spot = fb.frame.offset(addr) as *mut u8;
        *spot.offset(0) = rgb[fb.red_index];
        *spot.offset(1) = rgb[fb.green_index];
        *spot.offset(2) = rgb[fb.blue_index];
        // *spot.offset(3) = 0xFF;
    }
}

fn get_pixel_rgb_8(fb: &KoboFramebuffer1, x: u32, y: u32) -> [u8; 3] {
    let addr = (fb.var_info.xoffset as isize + x as isize) * (fb.bytes_per_pixel as isize)
        + (fb.var_info.yoffset as isize + y as isize) * (fb.fix_info.line_length as isize);
    let gray = unsafe { *(fb.frame.offset(addr) as *const u8) };
    [gray, gray, gray]
}

fn get_pixel_rgb_16(fb: &KoboFramebuffer1, x: u32, y: u32) -> [u8; 3] {
    let addr = (fb.var_info.xoffset as isize + x as isize) * (fb.bytes_per_pixel as isize)
        + (fb.var_info.yoffset as isize + y as isize) * (fb.fix_info.line_length as isize);
    let pair = unsafe {
        let spot = fb.frame.offset(addr) as *mut u8;
        [*spot.offset(0), *spot.offset(1)]
    };
    let red = pair[1] & 0b1111_1000;
    let green = ((pair[1] & 0b0000_0111) << 5) | ((pair[0] & 0b1110_0000) >> 3);
    let blue = (pair[0] & 0b0001_1111) << 3;
    [red, green, blue]
}

fn get_pixel_rgb_32(fb: &KoboFramebuffer1, x: u32, y: u32) -> [u8; 3] {
    let addr = (fb.var_info.xoffset as isize + x as isize) * (fb.bytes_per_pixel as isize)
        + (fb.var_info.yoffset as isize + y as isize) * (fb.fix_info.line_length as isize);
    unsafe {
        let spot = fb.frame.offset(addr) as *mut u8;
        [
            *spot.offset(fb.red_index as isize),
            *spot.offset(fb.green_index as isize),
            *spot.offset(fb.blue_index as isize),
        ]
    }
}

fn as_rgb_8(fb: &KoboFramebuffer1) -> Vec<u8> {
    let (width, height) = fb.dims();
    let mut rgb888 = Vec::with_capacity((width * height * 3) as usize);
    let rgb8 = fb.as_bytes();
    let virtual_width = fb.var_info.xres_virtual as usize;
    for (_, &gray) in rgb8
        .iter()
        .take(height as usize * virtual_width)
        .enumerate()
        .filter(|&(i, _)| i % virtual_width < width as usize)
    {
        rgb888.extend_from_slice(&[gray, gray, gray]);
    }
    rgb888
}

fn as_rgb_16(fb: &KoboFramebuffer1) -> Vec<u8> {
    let (width, height) = fb.dims();
    let mut rgb888 = Vec::with_capacity((width * height * 3) as usize);
    let rgb565 = fb.as_bytes();
    let virtual_width = fb.var_info.xres_virtual as usize;
    for (_, pair) in rgb565
        .chunks(2)
        .take(height as usize * virtual_width)
        .enumerate()
        .filter(|&(i, _)| i % virtual_width < width as usize)
    {
        let red = pair[1] & 0b1111_1000;
        let green = ((pair[1] & 0b0000_0111) << 5) | ((pair[0] & 0b1110_0000) >> 3);
        let blue = (pair[0] & 0b0001_1111) << 3;
        rgb888.extend_from_slice(&[red, green, blue]);
    }
    rgb888
}

fn as_rgb_32(fb: &KoboFramebuffer1) -> Vec<u8> {
    let (width, height) = fb.dims();
    let mut rgb888 = Vec::with_capacity((width * height * 3) as usize);
    let data = fb.as_bytes();
    let virtual_width = fb.var_info.xres_virtual as usize;
    for (_, color) in data
        .chunks(4)
        .take(height as usize * virtual_width)
        .enumerate()
        .filter(|&(i, _)| i % virtual_width < width as usize)
    {
        let red = color[fb.red_index];
        let green = color[fb.green_index];
        let blue = color[fb.blue_index];
        rgb888.extend_from_slice(&[red, green, blue]);
    }
    rgb888
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{BLACK, WHITE};
    use crate::geom::{BorderSpec, CornerSpec};

    const WIDTH: u32 = 131;
    const HEIGHT: u32 = 97;
    const OFFSET: u32 = 5;
    const UNTOUCHED: u8 = 0x5A;

    /// A screen that is smaller than its memory and doesn't start at the
    /// beginning of it.
    fn panel() -> KoboFramebuffer1 {
        let mut fb = KoboFramebuffer1::in_memory(WIDTH + 13, HEIGHT + 9, 13, 3).unwrap();
        let (frame, size) = (fb.frame as *mut u8, fb.frame_size);
        unsafe { slice::from_raw_parts_mut(frame, size) }.fill(UNTOUCHED);
        fb.var_info.xres = WIDTH;
        fb.var_info.yres = HEIGHT;
        fb.var_info.xoffset = OFFSET;
        fb.var_info.yoffset = OFFSET;
        fb.reset_content_tracking();
        fb
    }

    fn shown(fb: &KoboFramebuffer1) -> Vec<[u8; 3]> {
        (0..HEIGHT)
            .flat_map(|y| (0..WIDTH).map(move |x| (x, y)))
            .map(|(x, y)| (fb.get_pixel_rgb)(fb, x, y))
            .collect()
    }

    struct Noise(u32);

    impl Noise {
        fn below(&mut self, limit: u32) -> i32 {
            self.0 = self.0.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            ((self.0 >> 16) % limit) as i32
        }

        fn rect(&mut self) -> Rectangle {
            let (x, y) = (self.below(WIDTH - 40), self.below(HEIGHT - 40));
            rect![x, y, x + 25 + self.below(16), y + 25 + self.below(16)]
        }

        fn color(&mut self) -> Color {
            let [r, g, b] = std::array::from_fn(|_| self.below(256) as u8);
            if self.below(2) == 0 {
                Color::Gray(r)
            } else {
                Color::Rgb(r, g, b)
            }
        }

        fn pixmap(&mut self) -> Pixmap {
            let samples = [1, 3][self.below(2) as usize];
            let mut pixmap = Pixmap::new(40, 40, samples);
            for value in pixmap.data_mut() {
                *value = self.below(256) as u8;
            }
            pixmap
        }
    }

    fn paint(fb: &mut dyn Framebuffer, noise: &mut Noise) {
        let rect = noise.rect();
        let color = noise.color();
        match noise.below(6) {
            0 => fb.draw_rectangle(&rect, color),
            1 => {
                let pixmap = noise.pixmap();
                let exponent = [1.0, 1.8][noise.below(2) as usize];
                let frame = rect![0, 0, rect.width() as i32, rect.height() as i32];
                fb.draw_framed_pixmap_contrast(&pixmap, &frame, rect.min, exponent, 200.0);
            }
            2 => fb.invert_region(&rect),
            3 => fb.shift_region(&rect, noise.below(256) as u8),
            4 => {
                let border = BorderSpec {
                    thickness: noise.below(9) as u16,
                    color: BLACK,
                };
                fb.draw_rounded_rectangle_with_border(
                    &rect,
                    &CornerSpec::Uniform(noise.below(12)),
                    &border,
                    &color,
                );
            }
            _ => {
                let mask: Vec<u8> = (0..400).map(|_| noise.below(256) as u8).collect();
                fb.draw_mask(&mask, 20, (18, 20), rect.min, color);
            }
        }
    }

    #[test]
    fn drawing_matches_the_generic_versions() {
        let mut fb = panel();
        let mut reference = Pixmap::new(WIDTH, HEIGHT, 3);
        fb.draw_rectangle(&reference.rect(), WHITE);
        reference.draw_rectangle(&reference.rect(), WHITE);
        for step in 0..400 {
            paint(&mut fb, &mut Noise(step));
            paint(&mut reference, &mut Noise(step));
            assert!(
                shown(&fb).as_flattened() == reference.data(),
                "step {step} differs"
            );
        }
    }

    #[test]
    fn drawing_leaves_the_rest_of_the_memory_alone() {
        let mut fb = panel();
        fb.draw_rectangle(&rect![-50, -50, 500, 500], BLACK);
        let pixmap = Pixmap::new(300, 300, 3);
        fb.draw_pixmap(&pixmap, pt!(-20, -20));
        let stride = fb.fix_info.line_length as usize / 4;
        let (columns, rows) = (OFFSET..OFFSET + WIDTH, OFFSET..OFFSET + HEIGHT);
        for (index, pixel) in fb.as_bytes().chunks(4).enumerate() {
            let (x, y) = ((index % stride) as u32, (index / stride) as u32);
            if !columns.contains(&x) || !rows.contains(&y) {
                assert_eq!(pixel, [UNTOUCHED; 4], "{x}, {y}");
            }
        }
    }

    #[test]
    fn color_is_never_missed() {
        let mut fb = panel();
        fb.draw_rectangle(&rect![0, 0, WIDTH as i32, HEIGHT as i32], WHITE);
        assert!(!fb.tiles.any(&rect![0, 0, WIDTH as i32, HEIGHT as i32]));
        for step in 0..400 {
            paint(&mut fb, &mut Noise(step));
            for (index, &rgb) in shown(&fb).iter().enumerate() {
                let (x, y) = (index as i32 % WIDTH as i32, index as i32 / WIDTH as i32);
                assert!(
                    !is_colored(rgb) || fb.tiles.any(&rect![x, y, x + 1, y + 1]),
                    "step {step} at {x}, {y}"
                );
            }
        }
    }
}
