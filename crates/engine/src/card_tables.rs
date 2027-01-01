//! Where the VC-1 (D-50) and VC-2 (Vocal Designer) card OSes keep their stored patches in emulated
//! RAM, for the card OSes of the V-Synth XT 2.02 package.
//!
//! Each card keeps every stored patch in one table in `xt_ram`, entry after entry. The card plays a
//! patch from its entry when it is selected, and a `DT1` to a stored patch rewrites the entry in
//! place, so the table is the card's patch memory: its disk files are read only at boot. Writing an
//! entry straight into the table leaves the card as the `DT1`s that make the same entry do: the
//! same table, the same `RQ1` readback, and, once the entry is selected, the same temporary area and
//! bit-identical audio (the firmware tests in `tests/card_tables.rs` check it). On the VC-2 no
//! program change reaches the entries `SysEx` writes, so the entry is played from another slot on
//! both machines. The same patch reached instead by `DT1`s to the temporary area gives the same
//! temporary area on both cards, and on the VC-1 the same sound within -60 dB; on the VC-2 such
//! `DT1`s change the output even when they write the values already there, so that route's sound is
//! not compared there.
//!
//! - **VC-1.** 512 entries of 448 bytes: eight memory sets (I-1 to I-8) of 64 patches, entry
//!   `set * 64 + patch`. An entry is the patch in the D-50 `SysEx` layout, plain bytes, as in the
//!   temporary area. `SysEx` stored patches address the current memory set. MIDI selects a memory set
//!   with `CC 32` (bank select LSB, the set 0 to 7) followed by a program change 0 to 63; the set
//!   stays for later program changes. A program change of 64 or more is ignored, a `CC 32` above 7
//!   selects data past the table, and any `CC 0` (bank select MSB) makes the card ignore the program
//!   changes after it (every one sent in the following seconds, in the probes): restore must send
//!   `CC 32` and the program change only.
//! - **VC-2.** 128 entries of 5,028 bytes, in the card's own packed form. Program changes 0 to 63
//!   select entries 0 to 63 and higher ones are ignored; `CC 32` is ignored and any `CC 0` makes the
//!   card ignore the program changes after it, as on the VC-1. The 64 patches `SysEx` calls stored
//!   patches are entries 64 to 127, which no program change reaches. The factory files hold
//!   entries 64 to 127 equal to entries 0 to 63.
//!
//! The VC-1's edit buffer (the temporary area) and its selected memory set and patch are at fixed
//! places in RAM. The VC-2 keeps its edit buffer in patch objects allocated afresh at each program
//! change, in a layout of their own, and no fixed place holds its selected patch, so for the VC-2
//! [`edit_buffer_sysex`] and [`selected`] give `None`.

use std::ops::Range;

use machine::Machine;

use crate::card_sysex::{CARD_PATCHES, Model};
use crate::setup;

/// First byte of the VC-1 table in `xt_ram`: entry 0 (set I-1, patch 1). Found from the factory
/// files: every entry equals its 448 bytes of `VC1_I<set>.P10`, at [`VC1_FILE_HEADER`] onwards. A
/// `DT1` to a stored patch changes exactly its entry here, a program change plays the entry as
/// written here, and the two other copies of the sets in RAM (at `0x0139_FE50` and `0x01D0_8831`) do
/// neither.
const VC1_TABLE: usize = 0x01CD_0831;
/// Bytes in a VC-1 entry: the 448 bytes of the D-50 temporary area (`00 00 00` to `00 03 3F`).
const VC1_ENTRY_LEN: usize = 448;
/// VC-1 memory sets, I-1 to I-8, one file each.
const VC1_SETS: usize = 8;
/// Bytes before the first patch in a `VC1_I<set>.P10` file. The 64 patches follow, then data the
/// table does not hold.
const VC1_FILE_HEADER: usize = 0x10;
/// The VC-1 temporary area in `xt_ram`, 448 bytes in the `SysEx` layout, just before the table. Found
/// by search: after every program change it equals the full `RQ1` dump of the temporary area, and a
/// `DT1` to the temporary area's name changes exactly the 18 name bytes here.
const VC1_EDIT_BUFFER: usize = 0x01CD_0671;
/// The VC-1's selected patch in `xt_ram`, a little-endian `u16` holding `set * 64 + patch + 1`. Found
/// by search over program changes with and without `CC 32`, ignored program changes and `SysEx`
/// between them. Three places held the selection through all of them; this one sits next to the
/// selected memory set's byte (`0x01CA_E7A5`).
const VC1_SELECTED: usize = 0x01CA_E79C;

/// The names of the VC-1's PCM waves in `xt_ram`, in wave order: [`VC1_WAVES`] entries of
/// [`VC1_WAVE_STRIDE`] bytes, each a name of [`VC1_WAVE_NAME_LEN`] ASCII characters padded with spaces,
/// then zeros. Found by search for wave names in the running card's memory.
const VC1_WAVE_NAMES: usize = 0x015C_5ABC;
/// The VC-1's PCM waves, the values of a partial's PCM wave byte.
const VC1_WAVES: usize = 128;
const VC1_WAVE_STRIDE: usize = 8;
const VC1_WAVE_NAME_LEN: usize = 6;

/// First byte of the VC-2 table in `xt_ram`: entry 0. A `DT1` to stored patch `p` changes entry
/// `64 + p` here and nothing else in the table, and a program change plays the entry as written
/// here. The table at `0x0020_C230` holds the `.p02` file bodies byte for byte and is not changed by a
/// `DT1` (the factory copy).
const VC2_TABLE: usize = 0x01AD_DBF8;
/// Bytes in a VC-2 entry, the same as the patch data after a `.p02` file's 32-byte header, though
/// only the first [`VC2_FILE_PREFIX`] bytes of the two are equal.
const VC2_ENTRY_LEN: usize = 5_028;
/// VC-2 entries: files `001` to `128` of the patch folder.
const VC2_ENTRIES: usize = 128;
/// The entry of `SysEx` stored patch 0.
const VC2_SYSEX_FIRST: usize = 64;
/// Bytes at the start of a VC-2 entry that equal the start of the `.p02` file body. The rest of the
/// entry is in a form of the card's own, so [`verify`] checks the rest by equality instead: entries
/// whose files are equal must be equal.
const VC2_FILE_PREFIX: usize = 84;
/// Bytes of the header of a `.p02` file, before the patch data.
const VC2_FILE_HEADER: usize = 32;
/// The VC-2 patch folder on the internal disk: files `NNN <name>.p02`, `NNN` from `001`.
const VC2_PATCH_DIR: &str = "Internal.vc2/Patch";

/// Bytes in a selection record (the VC-1's `u16`).
const SELECTED_LEN: usize = 2;

/// Bytes in one stored patch entry.
#[must_use]
pub const fn entry_len(model: Model) -> usize {
    match model {
        Model::Vc1 => VC1_ENTRY_LEN,
        Model::Vc2 => VC2_ENTRY_LEN,
    }
}

/// Entries in the table: 512 on the VC-1 (8 sets of 64), 128 on the VC-2.
#[must_use]
pub const fn entries(model: Model) -> usize {
    match model {
        Model::Vc1 => VC1_SETS * CARD_PATCHES,
        Model::Vc2 => VC2_ENTRIES,
    }
}

/// The table's span in `xt_ram`.
#[must_use]
pub const fn table_range(model: Model) -> Range<usize> {
    let start = match model {
        Model::Vc1 => VC1_TABLE,
        Model::Vc2 => VC2_TABLE,
    };
    start..start + entries(model) * entry_len(model)
}

/// The names of the VC-1's 128 PCM waves, in the order of the PCM wave byte, read from the running card.
/// Empty unless every entry is a name, so a memory that is not the VC-1's gives none.
#[must_use]
pub fn vc1_wave_names(xt_ram: &[u8]) -> Vec<String> {
    let Some(table) = xt_ram.get(VC1_WAVE_NAMES..VC1_WAVE_NAMES + VC1_WAVES * VC1_WAVE_STRIDE) else { return Vec::new() };
    table
        .as_chunks::<VC1_WAVE_STRIDE>()
        .0
        .iter()
        .map(|entry| {
            let (name, end) = entry.split_at(VC1_WAVE_NAME_LEN);
            let named = name.iter().all(|b| (b' '..=b'~').contains(b)) && end.iter().all(|&b| b == 0);
            let name = str::from_utf8(name).ok().filter(|_| named)?.trim();
            (!name.is_empty()).then(|| name.to_owned())
        })
        .collect::<Option<_>>()
        .unwrap_or_default()
}

/// The bytes of entry `index`, or `None` past the table or past the end of `xt_ram`.
#[must_use]
pub fn entry(xt_ram: &[u8], model: Model, index: usize) -> Option<&[u8]> {
    xt_ram.get(entry_range(model, index)?)
}

/// Write entry `index`. Returns `false`, and writes nothing, for an index past the table, bytes that
/// are not one entry long, or a table past the end of `xt_ram`.
pub fn write_entry(xt_ram: &mut [u8], model: Model, index: usize, bytes: &[u8]) -> bool {
    if bytes.len() != entry_len(model) {
        return false;
    }
    let Some(slot) = entry_range(model, index).and_then(|r| xt_ram.get_mut(r)) else {
        return false;
    };
    slot.copy_from_slice(bytes);
    true
}

/// The span of entry `index` in `xt_ram`, or `None` past the table.
fn entry_range(model: Model, index: usize) -> Option<Range<usize>> {
    (index < entries(model)).then(|| {
        let start = table_range(model).start + index * entry_len(model);
        start..start + entry_len(model)
    })
}

/// The table entry that `SysEx` stored patch `patch` (`0..CARD_PATCHES`) addresses. On the VC-2 this
/// is entry `64 + patch`. On the VC-1 `SysEx` addresses the current memory set, and this is the entry
/// in set I-1, the set at boot; with set `s` current it is `s * 64 + patch`.
#[must_use]
pub const fn sysex_patch_entry(model: Model, patch: usize) -> usize {
    match model {
        Model::Vc1 => patch,
        Model::Vc2 => VC2_SYSEX_FIRST + patch,
    }
}

/// Whether the boot machine `m` holds the card's table where this module expects it: the table must
/// match the factory patch files on the machine's internal disk. On the VC-1 every entry equals its
/// bytes in the set files, and the selection and the edit buffer are where this module reads them:
/// the selection is an entry of the table and the edit buffer holds that entry. On the VC-2 the
/// start of every entry equals the start of its `.p02` body, and entries whose bodies are equal are
/// equal.
///
/// Load-time only: valid on a machine whose patches are the factory ones and whose edit buffer
/// holds the selected patch unchanged, as at boot. The engine checks its boot snapshot once at
/// each start; a machine the user has played or edited may fail it.
#[must_use]
pub fn verify(m: &Machine, model: Model) -> bool {
    let Some(nand) = m.board.nand.as_ref() else { return false };
    let raw = nand.raw();
    let Some(geometry) = setup::nand_geometry(raw.len()) else { return false };
    let Ok((mut image, _)) = ssfdc::read_logical(raw, geometry) else { return false };
    let Ok(volume) = fat16::Volume::open(&mut image) else { return false };
    let xt_ram = &m.board.xt_ram[..];
    match model {
        Model::Vc1 => verify_vc1(xt_ram, &volume),
        Model::Vc2 => verify_vc2(xt_ram, &volume),
    }
}

fn verify_vc1(xt_ram: &[u8], volume: &fat16::Volume<'_>) -> bool {
    vc1_selection_loaded(xt_ram)
        && (0..VC1_SETS).all(|set| {
        let Ok(file) = volume.read(&format!("VC1_I{}.P10", set + 1)) else { return false };
        let Some(patches) = file.get(VC1_FILE_HEADER..VC1_FILE_HEADER + CARD_PATCHES * VC1_ENTRY_LEN) else {
            return false;
        };
        patches
            .as_chunks::<VC1_ENTRY_LEN>()
            .0
            .iter()
            .enumerate()
            .all(|(patch, bytes)| entry(xt_ram, Model::Vc1, set * CARD_PATCHES + patch) == Some(&bytes[..]))
    })
}

/// Whether the VC-1's selection is an entry of its table and its edit buffer holds that entry's
/// bytes, as at boot, when the card plays the patch it has selected: the places a card read takes
/// the two from are checked as the table's place is.
fn vc1_selection_loaded(xt_ram: &[u8]) -> bool {
    selected(xt_ram, Model::Vc1).is_some_and(|sel| {
        let index = usize::from(sel.set) * CARD_PATCHES + usize::from(sel.patch);
        edit_buffer_sysex(xt_ram, Model::Vc1).is_some_and(|edit| entry(xt_ram, Model::Vc1, index) == Some(&edit[..]))
    })
}

fn verify_vc2(xt_ram: &[u8], volume: &fat16::Volume<'_>) -> bool {
    let Ok(listing) = volume.list(VC2_PATCH_DIR) else { return false };
    let mut bodies: Vec<Option<Vec<u8>>> = vec![None; VC2_ENTRIES];
    for file in listing.iter().filter(|e| !e.is_dir && e.name.to_ascii_lowercase().ends_with(".p02")) {
        let Some(index) = file.name.get(..3).and_then(|n| n.parse::<usize>().ok()).and_then(|n| n.checked_sub(1)) else {
            return false;
        };
        let Some(slot) = bodies.get_mut(index) else { return false };
        let Ok(bytes) = volume.read(&format!("{VC2_PATCH_DIR}/{}", file.name)) else { return false };
        if slot.is_some() || bytes.len() != VC2_FILE_HEADER + VC2_ENTRY_LEN {
            return false;
        }
        *slot = Some(bytes[VC2_FILE_HEADER..].to_vec());
    }
    let mut first_of: std::collections::HashMap<&[u8], usize> = std::collections::HashMap::new();
    for (index, body) in bodies.iter().enumerate() {
        let (Some(body), Some(bytes)) = (body, entry(xt_ram, Model::Vc2, index)) else { return false };
        if bytes[..VC2_FILE_PREFIX] != body[..VC2_FILE_PREFIX] {
            return false;
        }
        let first = *first_of.entry(body).or_insert(index);
        if entry(xt_ram, Model::Vc2, first) != Some(bytes) {
            return false;
        }
    }
    true
}

/// Whether the card keeps its edit buffer at a fixed place in RAM, so that a card read holds it
/// (see [`edit_buffer_sysex`]): the VC-1 does, the VC-2 does not.
#[must_use]
pub const fn edit_buffer_in_ram(model: Model) -> bool {
    matches!(model, Model::Vc1)
}

/// The card's temporary area in its `SysEx` linear layout (as [`crate::CardImage`] holds it), read
/// from RAM: 448 bytes on the VC-1. `None` on the VC-2, which keeps no such copy at a fixed place.
#[must_use]
pub fn edit_buffer_sysex(xt_ram: &[u8], model: Model) -> Option<Vec<u8>> {
    match model {
        Model::Vc1 => xt_ram.get(VC1_EDIT_BUFFER..VC1_EDIT_BUFFER + VC1_ENTRY_LEN).map(<[u8]>::to_vec),
        Model::Vc2 => None,
    }
}

/// Write `bytes` at offset `at` of the VC-1's temporary area. `false`, writing nothing, past its end.
pub(crate) fn write_vc1_edit_bytes(xt_ram: &mut [u8], at: usize, bytes: &[u8]) -> bool {
    let Some(area) = xt_ram.get_mut(VC1_EDIT_BUFFER..VC1_EDIT_BUFFER + VC1_ENTRY_LEN) else { return false };
    let Some(field) = area.get_mut(at..at + bytes.len()) else { return false };
    field.copy_from_slice(bytes);
    true
}

/// The patch a card plays: memory set and patch on the VC-1 (table entry `set * 64 + patch`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selected {
    /// Memory set 0 to 7 (I-1 to I-8) on the VC-1; 0 on the VC-2.
    pub set: u8,
    /// Patch 0 to 63 in the set.
    pub patch: u8,
}

/// The selected patch as the card holds it in RAM. `None` on the VC-2, which keeps it at no fixed
/// place, and for a VC-1 value outside the table.
#[must_use]
pub fn selected(xt_ram: &[u8], model: Model) -> Option<Selected> {
    match model {
        Model::Vc1 => selected_from(xt_ram.get(VC1_SELECTED..VC1_SELECTED + SELECTED_LEN)?),
        Model::Vc2 => None,
    }
}

/// The VC-1 selection record `raw` (two bytes) as a [`Selected`], or `None` for a value outside the
/// table.
fn selected_from(raw: &[u8]) -> Option<Selected> {
    let index = usize::from(u16::from_le_bytes([*raw.first()?, *raw.get(1)?])).checked_sub(1)?;
    (index < entries(Model::Vc1)).then(|| Selected {
        set: u8::try_from(index / CARD_PATCHES).unwrap_or(u8::MAX),
        patch: u8::try_from(index % CARD_PATCHES).unwrap_or(u8::MAX),
    })
}

/// Bytes a light read copies for `model`: the table, the edit buffer and the selection.
const fn read_len(model: Model) -> usize {
    let extra = match model {
        Model::Vc1 => VC1_ENTRY_LEN + SELECTED_LEN,
        Model::Vc2 => 0,
    };
    table_range(model).end - table_range(model).start + extra
}

/// The largest copy a light read makes (the bigger table plus edit buffer and selection), for buffer
/// capacity.
pub const READ_BYTES: usize = if read_len(Model::Vc1) > read_len(Model::Vc2) {
    read_len(Model::Vc1)
} else {
    read_len(Model::Vc2)
};

/// Copy what a light read holds into `out`, replacing its contents: the table, then on the VC-1 the
/// edit buffer and the selection record. `out` is appended to only, so with the capacity of
/// [`READ_BYTES`] it never allocates. Returns `false`, and leaves `out` empty, when `xt_ram` is too
/// short for any of it.
pub(crate) fn copy_read(xt_ram: &[u8], model: Model, out: &mut Vec<u8>) -> bool {
    out.clear();
    let Some(table) = xt_ram.get(table_range(model)) else { return false };
    out.extend_from_slice(table);
    if model == Model::Vc2 {
        return true;
    }
    let (Some(edit), Some(selection)) =
        (xt_ram.get(VC1_EDIT_BUFFER..VC1_EDIT_BUFFER + VC1_ENTRY_LEN), xt_ram.get(VC1_SELECTED..VC1_SELECTED + SELECTED_LEN))
    else {
        out.clear();
        return false;
    };
    out.extend_from_slice(edit);
    out.extend_from_slice(selection);
    true
}

/// A light read's copy, split into what [`copy_read`] put in it.
pub(crate) struct ReadParts<'a> {
    /// The whole table, [`entries`] entries of [`entry_len`] bytes.
    pub table: &'a [u8],
    /// The edit buffer in the `SysEx` layout; `None` on the VC-2.
    pub edit_buffer: Option<&'a [u8]>,
    /// The selected patch; `None` on the VC-2 and for a value outside the table.
    pub selected: Option<Selected>,
}

/// Split `raw`, a copy [`copy_read`] made for `model`. `None` when it is not [`read_len`] bytes.
pub(crate) fn split_read(raw: &[u8], model: Model) -> Option<ReadParts<'_>> {
    if raw.len() != read_len(model) {
        return None;
    }
    let table_len = table_range(model).len();
    let (table, rest) = raw.split_at(table_len);
    match model {
        Model::Vc1 => {
            let (edit, selection) = rest.split_at(VC1_ENTRY_LEN);
            Some(ReadParts { table, edit_buffer: Some(edit), selected: selected_from(selection) })
        }
        Model::Vc2 => Some(ReadParts { table, edit_buffer: None, selected: None }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_fit_in_xt_ram_and_do_not_overlap() {
        let vc1 = table_range(Model::Vc1);
        let vc2 = table_range(Model::Vc2);
        assert_eq!(vc1.len(), 512 * 448);
        assert_eq!(vc2.len(), 128 * 5_028);
        assert!(vc1.end <= 64 << 20 && vc2.end <= 64 << 20);
        assert_eq!(VC1_EDIT_BUFFER + VC1_ENTRY_LEN, VC1_TABLE);
        assert_eq!(READ_BYTES, 128 * 5_028);
    }

    /// The 128 names come out in order without their padding; one entry that is no name, or a memory
    /// that ends early, gives none at all.
    #[test]
    fn wave_names_are_all_or_none() {
        let mut ram = vec![0u8; VC1_WAVE_NAMES + VC1_WAVES * VC1_WAVE_STRIDE];
        assert!(vc1_wave_names(&ram).is_empty(), "blank memory holds no names");
        for (i, entry) in ram[VC1_WAVE_NAMES..].as_chunks_mut::<VC1_WAVE_STRIDE>().0.iter_mut().enumerate() {
            entry[..VC1_WAVE_NAME_LEN].copy_from_slice(format!("W{i:<5}").as_bytes());
        }
        let names = vc1_wave_names(&ram);
        assert_eq!(names.len(), VC1_WAVES);
        assert_eq!((names[0].as_str(), names[127].as_str()), ("W0", "W127"));
        assert!(vc1_wave_names(&ram[..ram.len() - 1]).is_empty());
        ram[VC1_WAVE_NAMES + 50 * VC1_WAVE_STRIDE + VC1_WAVE_NAME_LEN] = 1;
        assert!(vc1_wave_names(&ram).is_empty());
    }

    #[test]
    fn entries_are_bounded() {
        let mut ram = vec![0u8; 64 << 20];
        for model in [Model::Vc1, Model::Vc2] {
            let len = entry_len(model);
            let last = entries(model) - 1;
            assert!(write_entry(&mut ram, model, last, &vec![7; len]));
            assert_eq!(entry(&ram, model, last), Some(&vec![7; len][..]));
            assert_eq!(ram[table_range(model).end - 1], 7);
            assert_eq!(ram[table_range(model).end], 0);
            assert!(!write_entry(&mut ram, model, last + 1, &vec![7; len]));
            assert!(!write_entry(&mut ram, model, 0, &vec![7; len - 1]));
            assert_eq!(entry(&ram, model, last + 1), None);
            assert_eq!(entry(&ram[..table_range(model).start], model, 0), None);
        }
    }

    #[test]
    fn sysex_patches_and_selection() {
        assert_eq!(sysex_patch_entry(Model::Vc2, 5), 69);
        assert_eq!(sysex_patch_entry(Model::Vc1, 5), 5);
        let mut ram = vec![0u8; VC1_SELECTED + 2];
        assert_eq!(selected(&ram, Model::Vc1), None);
        ram[VC1_SELECTED..].copy_from_slice(&(7u16 * 64 + 40 + 1).to_le_bytes());
        assert_eq!(selected(&ram, Model::Vc1), Some(Selected { set: 7, patch: 40 }));
        ram[VC1_SELECTED..].copy_from_slice(&513u16.to_le_bytes());
        assert_eq!(selected(&ram, Model::Vc1), None);
        assert_eq!(selected(&ram, Model::Vc2), None);
        assert_eq!(edit_buffer_sysex(&ram, Model::Vc2), None);
    }

    /// The VC-1 check of the selection and the edit buffer: the selection must be an entry, and
    /// the edit buffer must hold it.
    #[test]
    fn vc1_selection_check() {
        let mut ram = vec![0u8; table_range(Model::Vc1).end];
        for (i, byte) in ram[table_range(Model::Vc1)].iter_mut().enumerate() {
            *byte = (i / VC1_ENTRY_LEN % 128) as u8;
        }
        let select = |ram: &mut Vec<u8>, raw: u16| ram[VC1_SELECTED..VC1_SELECTED + 2].copy_from_slice(&raw.to_le_bytes());
        let entry_65 = entry(&ram, Model::Vc1, 65).expect("entry").to_vec();
        ram[VC1_EDIT_BUFFER..VC1_EDIT_BUFFER + VC1_ENTRY_LEN].copy_from_slice(&entry_65);
        select(&mut ram, 66);
        assert!(vc1_selection_loaded(&ram), "set I-2, patch 2, loaded");
        select(&mut ram, 67);
        assert!(!vc1_selection_loaded(&ram), "the edit buffer is another entry");
        select(&mut ram, 0);
        assert!(!vc1_selection_loaded(&ram), "no selection");
        select(&mut ram, 513);
        assert!(!vc1_selection_loaded(&ram), "past the table");
    }

    #[test]
    fn a_read_copy_splits_back_into_its_parts() {
        let mut ram = vec![0u8; 64 << 20];
        let mut out = Vec::with_capacity(READ_BYTES);
        for model in [Model::Vc1, Model::Vc2] {
            let len = entry_len(model);
            assert!(write_entry(&mut ram, model, 3, &vec![9; len]));
            ram[VC1_EDIT_BUFFER..VC1_EDIT_BUFFER + VC1_ENTRY_LEN].fill(5);
            ram[VC1_SELECTED..VC1_SELECTED + 2].copy_from_slice(&66u16.to_le_bytes());
            assert!(copy_read(&ram, model, &mut out));
            assert_eq!(out.len(), read_len(model));
            assert!(out.capacity() <= READ_BYTES, "the copy did not reallocate");
            let parts = split_read(&out, model).expect("split");
            assert_eq!(parts.table, &ram[table_range(model)]);
            if model == Model::Vc1 {
                assert_eq!(parts.edit_buffer, edit_buffer_sysex(&ram, model).as_deref());
                assert_eq!(parts.selected, Some(Selected { set: 1, patch: 1 }));
            } else {
                assert_eq!((parts.edit_buffer, parts.selected), (None, None));
            }
            assert!(split_read(&out[1..], model).is_none());
        }
        assert!(!copy_read(&ram[..table_range(Model::Vc1).start], Model::Vc1, &mut out));
        assert!(out.is_empty());
    }
}
