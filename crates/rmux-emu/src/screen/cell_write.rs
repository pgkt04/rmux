// Ported from tmux screen-write.c @ 8f25579c
/*
 * Copyright (c) 2007 Nicholas Marriott <nicholas.marriott@gmail.com>
 *
 * Permission to use, copy, modify, and distribute this software for any
 * purpose with or without fee is hereby granted, provided that the above
 * copyright notice and this permission notice appear in all copies.
 *
 * THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
 * WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
 * MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
 * ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
 * WHATSOEVER RESULTING FROM LOSS OF MIND, USE, DATA OR PROFITS, WHETHER
 * IN AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING
 * OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
 */

use super::ScreenMode;
use super::write::{DrawCommand, ScreenWriteCtx};
use crate::cell::{DEFAULT_CELL, GridCell, GridCellFlags};
use crate::colour::Colour;
use crate::grid::GridLineFlags;
use rmux_util::utf8::Utf8Data;
use rmux_util::utf8::combined::{
    HangulJamoState, hanguljamo_check_state, has_zwj, is_hangul_filler, is_vs, is_zwj,
    should_combine,
};

impl ScreenWriteCtx<'_> {
    pub fn cell(&mut self, cell: &GridCell) {
        if cell.flags.contains(GridCellFlags::PADDING) || self.combine(cell) {
            return;
        }
        self.cell1(cell, 0);
    }

    fn cell1(&mut self, cell: &GridCell, old_width: u32) {
        let sx = self.screen.grid.sx();
        let sy = self.screen.grid.sy();
        let width = u32::from(cell.data.width);
        let mut insert_width = width;
        if width > sx {
            return;
        }
        self.flush(true);
        let wrap = self.screen.mode.contains(ScreenMode::WRAP);
        if !wrap && width > 1 && self.screen.cx != sx && self.screen.cx > sx - width {
            return;
        }

        if self.screen.cx <= sx - width {
            insert_width -= old_width;
        }
        if wrap && self.screen.cx > sx - width {
            self.linefeed(true, Colour::DEFAULT);
            self.set_cursor(Some(0), None);
            self.flush(false);
        }
        if self.screen.cx > sx - width || self.screen.cy > sy - 1 {
            return;
        }

        let insert = self.screen.mode.contains(ScreenMode::INSERT);
        let mut skip = true;
        let mut redraw = false;
        if insert && insert_width != 0 {
            if self.clear_padding(self.screen.cx + width - insert_width) {
                redraw = true;
            }
            if self.clear_padding(sx - insert_width) {
                redraw = true;
            }
            self.screen.grid.view_insert_cells(
                self.screen.cx + width - insert_width,
                self.screen.cy,
                insert_width,
                Colour::DEFAULT,
            );
            skip = false;
        }
        let mut snapshot = self.snapshot(false);
        if old_width != 0 {
            snapshot.invalidate_cursor = true;
        }
        let (x, y) = (self.screen.cx, self.screen.cy);
        if self
            .screen
            .grid
            .get_line(self.screen.grid.hsize() + y)
            .flags
            .contains(GridLineFlags::EXTENDED)
        {
            if self.clear_padding(x) {
                redraw = true;
                skip = false;
            }
            if self.clear_padding(x + width) {
                redraw = true;
                skip = false;
            }
        }
        for xx in x + 1..x + width {
            self.screen.grid.view_set_padding(xx, y, cell.bg);
            skip = false;
        }
        if skip {
            let line = self.screen.grid.get_line(self.screen.grid.hsize() + y);
            skip = if x >= line.cellsize() {
                cell.cells_equal(&DEFAULT_CELL)
            } else {
                let entry = &line.entries()[x as usize];
                let compact = entry.compact();
                !entry.is_extended()
                    && cell.flags == entry.flags()
                    && cell.attr.bits() == u16::from(compact.attr)
                    && cell.fg.0 == i32::from(compact.fg)
                    && cell.bg.0 == i32::from(compact.bg)
                    && cell.data.width == 1
                    && cell.data.size == 1
                    && compact.data == cell.data.data[0]
            };
        }
        let selected = self.screen.check_selection(x, y);
        if selected && !cell.flags.contains(GridCellFlags::SELECTED) {
            let mut stored = *cell;
            stored.flags.insert(GridCellFlags::SELECTED);
            self.screen.grid.view_set_cell(x, y, &stored);
        } else if !selected && cell.flags.contains(GridCellFlags::SELECTED) {
            let mut stored = *cell;
            stored.flags.remove(GridCellFlags::SELECTED);
            self.screen.grid.view_set_cell(x, y, &stored);
        } else if !skip {
            self.screen.grid.view_set_cell(x, y, cell);
        }
        if selected {
            skip = false;
        }
        let visible = self.fully_visible(x, y, width);
        let not_wrap = u32::from(!wrap);
        let next = if width <= sx - not_wrap && x <= sx - not_wrap - width {
            x + width
        } else {
            sx - not_wrap
        };
        self.set_cursor(Some(next), None);

        if insert && insert_width != 0 {
            self.flush(false);
            if self.policy.pane_backed && self.obscured() {
                if self.should_draw(y, 1) {
                    self.redraw_rows_snapshot(y, 1, snapshot);
                }
                return;
            }
            if self.should_draw(y, 1) {
                let mut inserted = snapshot;
                inserted.old_cx += width - insert_width;
                // C memsets the tty_ctx, so this command carries bg 0, not 8.
                self.emit(
                    DrawCommand::InsertCharacter {
                        count: insert_width,
                        bg: Colour(0),
                    },
                    inserted,
                );
            }
        }
        if skip || !self.should_draw(y, 1) {
            return;
        }
        if redraw && self.policy.pane_backed {
            self.redraw_rows_snapshot(y, 1, snapshot);
            return;
        }
        let mut display = if selected {
            self.screen.select_cell(cell)
        } else {
            *cell
        };
        if visible {
            if self.should_draw(y, 1) {
                self.emit(DrawCommand::Cell(&display), snapshot);
            }
            return;
        }
        display.data = Utf8Data::set(b' ');
        if !self.should_draw(y, 1) {
            return;
        }
        self.fully_visible(x, y, width);
        for i in 0..self.spans.len() {
            let (start, end) = (self.spans[i].start, self.spans[i].end);
            for xx in start..end {
                let mut positioned = snapshot;
                positioned.old_cx = xx;
                self.emit(DrawCommand::Cell(&display), positioned);
            }
        }
    }

    fn combine(&mut self, cell: &GridCell) -> bool {
        let data = &cell.data;
        if is_hangul_filler(data) {
            return true;
        }
        let mut force_wide = is_vs(data) && self.policy.variation_selector_always_wide;
        let zero_width = is_zwj(data) || is_vs(data) || data.width == 0;
        let (cx, cy) = (self.screen.cx, self.screen.cy);
        let sx = self.screen.grid.sx();
        if data.size < 2 || cx == 0 {
            return zero_width;
        }
        let mut n = 1;
        let mut last = self.screen.grid.view_get_cell(cx - n, cy);
        if cx != 1 && last.flags.contains(GridCellFlags::PADDING) {
            n = 2;
            last = self.screen.grid.view_get_cell(cx - n, cy);
        }
        if n != u32::from(last.data.width) || last.flags.contains(GridCellFlags::PADDING) {
            return zero_width;
        }
        if !zero_width {
            match hanguljamo_check_state(&last.data, data) {
                HangulJamoState::NotComposable => return true,
                HangulJamoState::Choseong => return false,
                HangulJamoState::Composable => {}
                HangulJamoState::NotHangulJamo => {
                    if should_combine(data, &last.data) {
                        force_wide = true;
                    } else if !has_zwj(&last.data) {
                        return false;
                    }
                }
            }
        }
        let end = usize::from(last.data.size) + usize::from(data.size);
        if end > last.data.data.len() {
            return zero_width;
        }
        self.flush(false);
        let start = usize::from(last.data.size);
        last.data.data[start..end].copy_from_slice(data.bytes());
        last.data.size = end as u8;
        if last.data.width == 1 && force_wide {
            if sx < 2 || (cx == sx && !self.screen.mode.contains(ScreenMode::WRAP)) {
                return true;
            }
            last.data.width = 2;
            if cx == sx {
                let mut cleared = last;
                cleared.data = Utf8Data::set(b' ');
                self.set_cursor(Some(cx - 1), Some(cy));
                self.cell1(&cleared, 1);
            }
            self.set_cursor(Some(cx - 1), Some(cy));
            self.cell1(&last, 1);
            return true;
        }
        self.screen.grid.view_set_cell(cx - n, cy, &last);
        if !self.fully_visible(cx - n, cy, n) {
            return true;
        }
        self.set_cursor(Some(cx - n), Some(cy));
        let snapshot = self.snapshot(false);
        if self.should_draw(cy, 1) {
            self.emit(DrawCommand::Cell(&last), snapshot);
        }
        self.set_cursor(Some(cx), Some(cy));
        true
    }

    pub(crate) fn clear_cell(&mut self, x: u32, y: u32) {
        let cell = GridCell {
            bg: self.screen.grid.view_get_cell(x, y).bg,
            ..DEFAULT_CELL
        };
        self.screen.grid.view_set_cell(x, y, &cell);
    }

    pub(crate) fn clear_padding(&mut self, px: u32) -> bool {
        let sx = self.screen.grid.sx();
        let y = self.screen.cy;
        if px >= sx {
            return false;
        }
        let mut gc = self.screen.grid.view_get_cell(px, y);
        if !gc.flags.contains(GridCellFlags::PADDING) {
            return false;
        }
        let mut xx = px;
        while xx > 0 {
            xx -= 1;
            gc = self.screen.grid.view_get_cell(xx, y);
            if !gc.flags.contains(GridCellFlags::PADDING) {
                break;
            }
        }
        let tab = gc.flags.contains(GridCellFlags::TAB);
        let blank = if tab {
            let mut blank = gc;
            blank.flags.remove(GridCellFlags::TAB);
            blank.data = Utf8Data::set(b' ');
            blank
        } else {
            DEFAULT_CELL
        };
        loop {
            if tab {
                self.screen.grid.view_set_cell(xx, y, &blank);
            } else {
                self.clear_cell(xx, y);
            }
            xx += 1;
            if xx == sx {
                break;
            }
            gc = self.screen.grid.view_get_cell(xx, y);
            if !gc.flags.contains(GridCellFlags::PADDING) {
                break;
            }
        }
        true
    }
}
