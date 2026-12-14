//! Shared native table column geometry for planning and editable composition.
use crate::{Emu, TableColumnAlignment, TableContent};

pub const TABLE_CELL_PADDING_X: Emu = 114_300;
pub const TABLE_CELL_PADDING_Y: Emu = 63_500;

/// Generated headers use regular text one point smaller than the table body.
pub fn table_row_font_size(body_size: u32, header: bool) -> u32 {
    if header {
        body_size.saturating_sub(100).max(100)
    } else {
        body_size
    }
}

/// Stable source-wide weights keep continuation pages on identical column guides.
pub fn table_column_weights(table: &TableContent) -> Vec<u64> {
    let mut weights = vec![4u64; table.columns.len()];
    for row in &table.rows {
        for (index, cell) in row.cells.iter().enumerate() {
            let Some(column) = table.columns.get(index) else {
                continue;
            };
            let preferred = cell
                .content
                .runs
                .iter()
                .map(|run| {
                    run.math.as_ref().map_or_else(
                        || run.text.chars().count() as u64,
                        |math| u64::from(math.width.div_ceil(500)),
                    )
                })
                .sum::<u64>()
                .clamp(4, 48);
            let alignment_weight = match column.alignment {
                TableColumnAlignment::Start => 10,
                TableColumnAlignment::Center => 11,
                TableColumnAlignment::End => 12,
            };
            weights[index] = weights[index].max(preferred.saturating_mul(alignment_weight) / 10);
        }
    }
    // A wide table keeps its leading key column comfortably identifiable while all columns remain
    // part of the same native table rather than becoming horizontally duplicated fragments.
    if weights.len() >= 6 {
        let other_count = u64::try_from(weights.len() - 1).unwrap_or(u64::MAX);
        let other_average = weights.iter().skip(1).sum::<u64>() / other_count;
        weights[0] = weights[0].max(other_average.saturating_mul(3) / 2);
    }
    weights
}

/// Reserve one EMU per column, then distribute the remainder deterministically.
pub fn table_column_widths(table: &TableContent, total: Emu) -> Option<Vec<Emu>> {
    let weights = table_column_weights(table);
    let count = i64::try_from(weights.len()).ok()?;
    if count == 0 || total < count {
        return None;
    }
    let sum = weights.iter().copied().sum::<u64>();
    let available = total - count;
    let mut used = 0;
    Some(
        weights
            .iter()
            .enumerate()
            .map(|(index, weight)| {
                let width = if index + 1 == weights.len() {
                    total - used
                } else {
                    i64::try_from(u128::from(*weight) * available as u128 / u128::from(sum))
                        .unwrap_or(i64::MAX)
                        + 1
                };
                used += width;
                width
            })
            .collect(),
    )
}
