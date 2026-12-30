//! The framebuffer below the kernel's log, which user code maps through a
//! memory object cut from the root resource (ADR 0016). While one holds it,
//! the log keeps to its first [`LOG_ROWS`] rows; once it is gone, the log's
//! drainer takes the rest of the screen back.

use core::sync::atomic::{AtomicBool, Ordering};

use thisos_abi::{Error, FramebufferInfo, PixelFormat};
use thisos_hal::{FramebufferPages as _, Platform};

use crate::memory::FramebufferPages;
use crate::user::Big;
use crate::{Arch, logger};

/// The rows of the log that stay on the screen while user code has the rest.
pub const LOG_ROWS: usize = 10;

/// Whether a [`Hold`] exists. The logger's drainer reads it with the sinks
/// locked before it takes a row back, and a cut sets it before it locks them
/// to shrink the log, so no row comes back to the log after that.
static HELD: AtomicBool = AtomicBool::new(false);

/// Whether user code has the screen below the log, or a cut is under way.
pub fn held() -> bool {
    HELD.load(Ordering::Acquire)
}

/// The one claim on the screen below the log, until it drops.
struct Hold;

impl Drop for Hold {
    // May run under any lock a memory object drops under, so it leaves the
    // redraw to the drainer.
    fn drop(&mut self) {
        HELD.store(false, Ordering::Release);
        logger::wake();
    }
}

/// The framebuffer's pages below the log.
pub struct Lower {
    pub pages: FramebufferPages,
    pub info: FramebufferInfo,
    _hold: Hold,
}

impl Lower {
    /// Shrinks the log and takes the screen below it, cleared to black,
    /// without `big` for the clear, which a slow framebuffer draws out.
    /// Fails with [`Error::Conflict`] while another `Lower` exists, or with
    /// [`Error::AccessDenied`] when there is no framebuffer the
    /// architecture grants, or none of it is below the log.
    pub fn cut(big: &mut Big) -> Result<Self, Error> {
        if HELD.swap(true, Ordering::AcqRel) {
            return Err(Error::Conflict);
        }
        let hold = Hold;
        let screen = logger::screen().ok_or(Error::AccessDenied)?;
        let pages = screen
            .line
            .checked_mul(4 * screen.stride)
            .and_then(Arch::framebuffer_pages)
            .ok_or(Error::AccessDenied)?;
        let info = info(&screen, pages.start(), pages.count()).ok_or(Error::AccessDenied)?;
        logger::shrink();
        big.unlocked(logger::clear_below);
        Ok(Self {
            pages,
            info,
            _hold: hold,
        })
    }
}

/// The screen a cut divides.
pub struct Screen {
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub format: PixelFormat,
    /// The first line of pixels below the log's [`LOG_ROWS`].
    pub line: usize,
}

/// What `count` pages of `screen` hold that start `start` bytes from its
/// first pixel, or `None` if that is no whole line of pixels.
fn info(screen: &Screen, start: usize, count: usize) -> Option<FramebufferInfo> {
    let line = 4 * screen.stride;
    let first = start.div_ceil(line);
    let offset = first * line - start;
    let len = 4096 * count;
    let lines = len.checked_sub(offset)? / line;
    let height = lines.min(screen.height.checked_sub(first)?);
    if height == 0 {
        return None;
    }
    let word = |value: usize| u32::try_from(value).ok();
    Some(FramebufferInfo {
        width: word(screen.width)?,
        height: word(height)?,
        stride: word(screen.stride)?,
        offset: word(offset)?,
        len: word(len)?,
        format: screen.format,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_arch = "x86_64")]
    use crate::testing::{ExpectPanic, spin_until};

    #[test_case]
    fn the_first_line_is_the_first_whole_one_in_the_pages() {
        // Lines of 7680 bytes, as on the test laptop.
        let screen = Screen {
            width: 1900,
            height: 1200,
            stride: 1920,
            format: PixelFormat::Bgr,
            line: 308,
        };
        let layout = |start, count| {
            info(&screen, start, count).map(|info| (info.offset, info.height, info.len))
        };
        // Line 308 starts 2048 bytes into a page, so the pages start in it.
        let start = (308 * 7680usize).next_multiple_of(4096);
        assert_eq!(start - 308 * 7680, 2048);
        let count = 1200 * 7680 / 4096 - start / 4096;
        let len = 4096 * u32::try_from(count).unwrap_or(0);
        assert_eq!(layout(start, count), Some((5632, 891, len)));
        // On a line's start, and with a last line cut short.
        assert_eq!(layout(8 * 7680, 15), Some((0, 8, 61440)));
        assert_eq!(layout(8 * 7680, 14), Some((0, 7, 57344)));
        // Memory past the last visible line isn't one.
        assert_eq!(layout(1192 * 7680, 30), Some((0, 8, 122_880)));
        assert_eq!(layout(1200 * 7680, 15), None);
        assert_eq!(layout(start, 1), None);
    }

    #[cfg(target_arch = "aarch64")]
    #[test_case]
    fn aarch64_grants_no_framebuffer_and_keeps_the_log_whole() {
        let rows = logger::tests::rows();
        for _ in 0..2 {
            let error = Lower::cut(&mut Big::none()).err();
            assert_eq!(error, Some(Error::AccessDenied));
        }
        assert_eq!(logger::tests::rows(), rows);
    }

    #[cfg(target_arch = "x86_64")]
    fn cut() -> Lower {
        match Lower::cut(&mut Big::none()) {
            Ok(lower) => lower,
            Err(e) => panic!("cutting the framebuffer failed: {e:?}"),
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test_case]
    fn the_log_shrinks_for_a_cut_and_grows_back_after() {
        let whole = || logger::tests::rows() == logger::tests::max_rows();
        // An earlier test's cut may still be growing back.
        spin_until("the log to have the whole screen", whole);
        let lower = cut();
        assert_eq!(logger::tests::rows(), LOG_ROWS);
        let error = Lower::cut(&mut Big::none()).err();
        assert_eq!(error, Some(Error::Conflict));
        log::info!("logged on a split screen");
        assert_eq!(logger::tests::rows(), LOG_ROWS);
        drop(lower);
        // While the log may still be growing.
        let again = cut();
        assert_eq!(logger::tests::rows(), LOG_ROWS);
        drop(again);
        spin_until("the log to grow back", whole);
    }

    #[cfg(target_arch = "x86_64")]
    #[test_case]
    const A_PANIC_TAKES_A_SPLIT_SCREEN_BACK: ExpectPanic = ExpectPanic {
        name: "thisos_kernel::framebuffer::tests::a_panic_takes_a_split_screen_back",
        run: || {
            let _lower = cut();
            panic!("panicked on a split screen");
        },
        message: "panicked on a split screen",
        after: Some(|| logger::tests::rows() == logger::tests::max_rows()),
    };
}
