//! Synthetic XPRESS-Huffman media with two copies of a file inventory.
use noelle::session::encode_reply;
use noelle_engine::{Engine, Session};
use noelle_types::SqlValue::{BigInt, Null, String as Text};

fn put(b: &mut [u8], at: usize, n: usize) {
    b[at..at + 2].copy_from_slice(&u16::try_from(n).unwrap().to_le_bytes());
}
fn name(b: &mut [u8], at: usize, start: usize, value: &str) {
    let bytes: Vec<_> = value.encode_utf16().flat_map(u16::to_le_bytes).collect();
    put(b, at, bytes.len());
    put(b, at + 2, start);
    b[start..start + bytes.len()].copy_from_slice(&bytes);
}
fn frame(out: &mut Vec<u8>, offset: usize) {
    let mut data = vec![0u8; 8192];
    data[..4].copy_from_slice(b"SSET");
    data[2048..2052].copy_from_slice(b"MSCI");
    let info = &mut data[offset..];
    info[..4].copy_from_slice(b"SCIN");
    put(info, 4, 442);
    put(info, 380, 1);
    put(info, 384, 2);
    let group = &mut info[442..];
    group[..4].copy_from_slice(b"SFGI");
    put(group, 4, 238);
    put(group, 12, 1);
    name(group, 16, 224, "PRIMARY");
    for (i, (logical, physical)) in [("Books", "/a.mdf"), ("Journal", "/b.ldf")]
        .into_iter()
        .enumerate()
    {
        let f = &mut group[238 + i * 1100..];
        f[..4].copy_from_slice(b"SFIN");
        put(f, 4, 1100);
        put(f, 20, i + 1);
        put(f, 36, 1 - i);
        put(f, 40, 8192 * (i + 1));
        put(f, 86, 32768);
        name(f, 48, 1028, logical);
        name(f, 52, 1060, physical);
    }
    group[2440..2444].copy_from_slice(b"SPAD");
    literal(out, &data);
}
fn literal(out: &mut Vec<u8>, data: &[u8]) {
    let mut header = [0; 28];
    header[0] = 33;
    header[1] = 16;
    put(&mut header, 2, 256 + 8192 + 4);
    out.extend(header);
    // 256 literal codes, all eight bits; no back references.
    out.extend([0x88; 128]);
    out.extend([0; 128]);
    for pair in data.as_chunks::<2>().0.iter() {
        out.extend([pair[1], pair[0]]);
    }
    out.extend([0; 4]);
}

#[test]
fn native_file_list_over_tds() {
    let mut b = vec![0; 8192];
    b[..9].copy_from_slice(b"MSSQLBAK\x02");
    frame(&mut b, 2126);
    frame(&mut b, 4174);
    let end = b.len().next_multiple_of(4096);
    b.resize(end + 12288, 0);
    for i in [4096, end, end + 8192] {
        b[i..i + 4].copy_from_slice(b"SFMB");
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("unrelated.bak");
    std::fs::write(&file, &b).unwrap();
    let sql = format!("RESTORE FILELISTONLY FROM DISK = '{}'", file.display());
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let result = engine.execute(&mut session, &sql);
    assert!(result.error.is_none(), "{:?}", result.error);
    assert_eq!(
        result.result_sets[0].rows,
        vec![
            vec![
                Text("Books".into()),
                Text("/a.mdf".into()),
                Text("D".into()),
                Text("PRIMARY".into()),
                BigInt(8192),
                BigInt(32768),
                BigInt(1)
            ],
            vec![
                Text("Journal".into()),
                Text("/b.ldf".into()),
                Text("L".into()),
                Null,
                BigInt(16384),
                BigInt(32768),
                BigInt(2)
            ]
        ]
    );
    let reply = encode_reply(&result, false);
    assert!(reply.windows(10).any(|w| w == b"B\0o\0o\0k\0s\0"));
    std::fs::write(file, &b[..end]).unwrap();
    let failed = engine.execute(&mut session, &sql);
    assert_eq!(
        encode_reply(&failed, false)[0],
        noelle_tds::token::token_id::ERROR
    );
}

fn page(b: &mut Vec<u8>, id: usize, object: usize, index: usize, rows: Vec<Vec<u8>>) {
    let mut p = [0u8; 8192];
    p[0] = 1;
    p[1] = 1;
    p[5] = 2;
    put(&mut p, 6, index);
    put(&mut p, 22, rows.len());
    put(&mut p, 24, object);
    put(&mut p, 32, id);
    put(&mut p, 36, 1);
    let mut at = 96;
    for (i, row) in rows.iter().enumerate() {
        put(&mut p, 8190 - i * 2, at);
        p[at..at + row.len()].copy_from_slice(row);
        at += row.len();
    }
    put(&mut p, 30, at);
    let mut sum = 0u32;
    for (i, w) in p.as_chunks::<4>().0.iter().enumerate() {
        sum ^= u32::from_le_bytes(*w).rotate_left(15 - (i / 128) as u32);
    }
    p[60..64].copy_from_slice(&sum.to_le_bytes());
    literal(b, &p);
}
fn named(fixed: usize, label: &str) -> Vec<u8> {
    let mut row = vec![0; fixed + 7];
    row[0] = 0x30;
    put(&mut row, 2, fixed);
    put(&mut row, fixed, 1);
    put(&mut row, fixed + 3, 1);
    row.extend(label.encode_utf16().flat_map(u16::to_le_bytes));
    let n = row.len();
    put(&mut row, fixed + 5, n);
    row
}
fn tiny_backup() -> Vec<u8> {
    let mut b = vec![0; 8192];
    b[..9].copy_from_slice(b"MSSQLBAK\x02");
    frame(&mut b, 2126);
    let mut object = named(48, "Item");
    put(&mut object, 4, 700);
    put(&mut object, 8, 1);
    object[17..19].copy_from_slice(b"U ");
    put(&mut object, 24, 1);
    page(&mut b, 10, 34, 1, vec![object]);
    let mut col = named(45, "qty");
    put(&mut col, 4, 700);
    put(&mut col, 10, 1);
    col[14] = 56;
    put(&mut col, 19, 4);
    page(&mut b, 11, 41, 1, vec![col]);
    let mut partition = vec![0; 57];
    partition[0] = 16;
    put(&mut partition, 4, 800);
    put(&mut partition, 13, 700);
    put(&mut partition, 31, 3);
    page(&mut b, 12, 5, 0, vec![partition]);
    let mut unit = vec![0; 69];
    unit[0] = 16;
    put(&mut unit, 6, 900);
    put(&mut unit, 10, 256);
    unit[12] = 1;
    put(&mut unit, 13, 800);
    page(&mut b, 13, 7, 0, vec![unit]);
    let row = vec![16, 0, 8, 0, 42, 0, 0, 0, 1, 0, 0];
    let mut null = row.clone();
    null[10] = 1;
    page(&mut b, 14, 900, 256, vec![row.clone(), null, row]);
    frame(&mut b, 4174);
    let end = b.len().next_multiple_of(4096);
    b.resize(end + 12288, 0);
    for i in [4096, end, end + 8192] {
        b[i..i + 4].copy_from_slice(b"SFMB");
    }
    b
}

#[test]
fn restore_is_atomic_and_databases_are_independent() {
    use noelle_types::SqlValue::Int;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("seed.bak");
    let mut bytes = tiny_backup();
    std::fs::write(&file, &bytes).unwrap();
    let engine = Engine::new();
    let mut s = Session::new("master", "sa");
    let disk = format!("FROM DISK = '{}'", file.display());
    let restore = format!(
        "RESTORE DATABASE alpha {disk} WITH REPLACE, MOVE 'Books' TO '/a', MOVE 'Journal' TO '/b'"
    );
    let run = |s: &mut Session, sql: &str| {
        let result = engine.execute(s, sql);
        assert!(result.error.is_none(), "{sql}: {:?}", result.error);
        result
    };
    run(&mut s, &restore);
    run(&mut s, &format!("RESTORE DATABASE beta {disk}"));
    let mut other = Session::new("alpha", "sa");
    run(&mut other, "DELETE FROM Item");
    let expected = vec![vec![Int(42)], vec![Null], vec![Int(42)]];
    assert_eq!(
        run(&mut s, "USE beta; SELECT qty FROM Item").result_sets[0].rows,
        expected
    );
    for sql in [
        format!("RESTORE DATABASE alpha {disk}"),
        restore.replace("Books", "Unknown"),
    ] {
        assert!(engine.execute(&mut s, &sql).error.is_some());
    }
    assert!(
        run(&mut other, "SELECT qty FROM Item").result_sets[0]
            .rows
            .is_empty()
    );
    run(&mut s, &restore);
    assert_eq!(
        run(&mut other, "SELECT qty FROM Item").result_sets[0].rows,
        expected
    );
    run(&mut other, "BEGIN TRAN; DELETE FROM Item");
    assert!(engine.execute(&mut s, &restore).error.is_some());
    run(&mut other, "ROLLBACK");
    // Damage a data byte in the last row page, leaving both inventories intact.
    bytes[8192 + 5 * (28 + 256 + 8192 + 4) + 28 + 256 + 101] ^= 1;
    std::fs::write(&file, &bytes).unwrap();
    assert!(engine.execute(&mut s, &restore).error.is_some());
    assert_eq!(
        run(&mut other, "SELECT qty FROM Item").result_sets[0].rows,
        expected
    );
}

#[test]
fn restore_identity_primary_key_and_secondary_index() {
    let mut b = vec![0; 8192];
    b[..9].copy_from_slice(b"MSSQLBAK\x02");
    frame(&mut b, 2126);
    let mut object = named(48, "Ticket");
    put(&mut object, 4, 700);
    put(&mut object, 8, 1);
    object[17..19].copy_from_slice(b"U ");
    put(&mut object, 24, 1);
    page(&mut b, 10, 34, 1, vec![object]);
    let mut col = named(45, "id");
    put(&mut col, 4, 700);
    put(&mut col, 10, 1);
    col[14] = 56;
    put(&mut col, 19, 4);
    put(&mut col, 27, 5);
    put(&mut col, 48, 2);
    put(&mut col, 50, 58);
    col.splice(52..52, [71, 0]);
    for value in [14_i32, 2, 10] {
        col.extend(value.to_le_bytes());
    }
    col.push(0);
    page(&mut b, 11, 41, 1, vec![col]);
    let mut part = vec![0; 57];
    part[0] = 16;
    put(&mut part, 4, 800);
    put(&mut part, 13, 700);
    put(&mut part, 17, 1);
    put(&mut part, 31, 1);
    page(&mut b, 12, 5, 0, vec![part]);
    let mut unit = vec![0; 69];
    unit[0] = 16;
    put(&mut unit, 6, 900);
    put(&mut unit, 10, 256);
    unit[12] = 1;
    put(&mut unit, 13, 800);
    page(&mut b, 13, 7, 0, vec![unit]);
    page(
        &mut b,
        14,
        900,
        256,
        vec![vec![16, 0, 8, 0, 14, 0, 0, 0, 1, 0, 0]],
    );
    let mut indexes = Vec::new();
    let mut keys = Vec::new();
    for (id, flags, label) in [(1, 43, "PK_Ticket"), (2, 3, "IX_Ticket")] {
        let mut ix = named(39, label);
        put(&mut ix, 4, 700);
        put(&mut ix, 8, id);
        put(&mut ix, 12, flags);
        put(&mut ix, 14, 8);
        indexes.push(ix);
        let mut key = vec![0; 28];
        key[0] = 16;
        put(&mut key, 4, 700);
        put(&mut key, 8, id);
        put(&mut key, 12, 1);
        put(&mut key, 16, 3);
        put(&mut key, 20, 1);
        keys.push(key);
    }
    page(&mut b, 15, 54, 1, indexes);
    page(&mut b, 16, 55, 1, keys);
    frame(&mut b, 4174);
    let end = b.len().next_multiple_of(4096);
    b.resize(end + 12288, 0);
    for i in [4096, end, end + 8192] {
        b[i..i + 4].copy_from_slice(b"SFMB");
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ticket.bak");
    std::fs::write(&file, b).unwrap();
    let engine = Engine::new();
    let mut s = Session::new("master", "sa");
    let result = engine.execute(
        &mut s,
        &format!("RESTORE DATABASE tickets FROM DISK = '{}'", file.display()),
    );
    assert!(result.error.is_none(), "{:?}", result.error);
    let result = engine.execute(
        &mut s,
        "USE tickets; INSERT INTO Ticket DEFAULT VALUES; SELECT id FROM Ticket ORDER BY id",
    );
    assert!(result.error.is_none(), "{:?}", result.error);
    assert_eq!(
        result.result_sets[0].rows,
        vec![
            vec![noelle_types::SqlValue::Int(14)],
            vec![noelle_types::SqlValue::Int(16)]
        ]
    );
    let indexes = engine.execute(
        &mut s,
        "SELECT name FROM sys.indexes WHERE name IN ('IX_Ticket','PK_Ticket') ORDER BY name",
    );
    assert_eq!(
        indexes.result_sets[0].rows,
        vec![
            vec![Text("IX_Ticket".into())],
            vec![Text("PK_Ticket".into())]
        ]
    );
}

fn page_typed(
    b: &mut Vec<u8>,
    page_type: u8,
    id: usize,
    object: usize,
    index: usize,
    rows: Vec<Vec<u8>>,
) {
    let mut p = [0u8; 8192];
    p[0] = 1;
    p[1] = page_type;
    p[5] = 2;
    put(&mut p, 6, index);
    put(&mut p, 22, rows.len());
    put(&mut p, 24, object);
    put(&mut p, 32, id);
    put(&mut p, 36, 1);
    let mut at = 96;
    for (i, row) in rows.iter().enumerate() {
        put(&mut p, 8190 - i * 2, at);
        p[at..at + row.len()].copy_from_slice(row);
        at += row.len();
    }
    put(&mut p, 30, at);
    let mut sum = 0u32;
    for (i, w) in p.as_chunks::<4>().0.iter().enumerate() {
        sum ^= u32::from_le_bytes(*w).rotate_left(15 - (i / 128) as u32);
    }
    p[60..64].copy_from_slice(&sum.to_le_bytes());
    literal(b, &p);
}

fn put_u32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn sysobjval_row(oid: u32, subobjid: u32, payload: &[u8], is_lob: bool) -> Vec<u8> {
    // Fixed layout: [0]=0x30, [2..4]=fixed(13), [4]=valclass(1), [5..9]=objid, [9..13]=subobjid
    // Null bitmap: [13..15]=ncols(4), [15]=0x00
    // Var array: [16..18]=nvar(2), [18..20]=end0(22), [20..22]=end1(|0x8000 if lob)
    let mut row = vec![0u8; 22];
    row[0] = 0x30;
    put(&mut row, 2, 13);
    row[4] = 1;
    put_u32(&mut row, 5, oid);
    put_u32(&mut row, 9, subobjid);
    put(&mut row, 13, 4);
    put(&mut row, 16, 2);
    put(&mut row, 18, 22);
    row.extend_from_slice(payload);
    let end1 = row.len() | if is_lob { 0x8000 } else { 0 };
    put(&mut row, 20, end1);
    row
}

fn lob_data_record(payload: &[u8]) -> Vec<u8> {
    let mut rec = vec![0u8; 14 + payload.len()];
    let len = rec.len();
    rec[0] = 0x08;
    put(&mut rec, 2, len);
    put(&mut rec, 12, 3); // DATA node
    rec[14..].copy_from_slice(payload);
    rec
}

fn encrypt_for_test(guid: &[u8; 16], oid: i32, sub: u16, sql: &str) -> Vec<u8> {
    // Reference SHA-1 + RC4 matching SQL Server WITH ENCRYPTION.
    let mut km = [0u8; 22];
    km[..16].copy_from_slice(guid);
    km[16..20].copy_from_slice(&oid.to_le_bytes());
    km[20..22].copy_from_slice(&sub.to_le_bytes());
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut msg = km.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((km.len() as u64) * 8).to_be_bytes());
    let mut w = [0u32; 80];
    for i in 0..16 {
        w[i] = u32::from_be_bytes(msg[i * 4..i * 4 + 4].try_into().unwrap());
    }
    for i in 16..80 {
        w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
    }
    let [mut a, mut b, mut c, mut d, mut e] = h;
    for (i, &wi) in w.iter().enumerate() {
        let (f, k) = match i {
            0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
            20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
            40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDCu32),
            _ => (b ^ c ^ d, 0xCA62_C1D6u32),
        };
        let tmp = a
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k)
            .wrapping_add(wi);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = tmp;
    }
    h[0] = h[0].wrapping_add(a);
    h[1] = h[1].wrapping_add(b);
    h[2] = h[2].wrapping_add(c);
    h[3] = h[3].wrapping_add(d);
    h[4] = h[4].wrapping_add(e);
    let mut key = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        key[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    let mut s = [0u8; 256];
    for (i, slot) in s.iter_mut().enumerate() {
        *slot = i as u8;
    }
    let mut j = 0u8;
    for i in 0..256 {
        j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
        s.swap(i, usize::from(j));
    }
    let mut i = 0u8;
    j = 0;
    let utf16: Vec<u8> = sql.encode_utf16().flat_map(u16::to_le_bytes).collect();
    utf16
        .into_iter()
        .map(|byte| {
            i = i.wrapping_add(1);
            j = j.wrapping_add(s[usize::from(i)]);
            s.swap(usize::from(i), usize::from(j));
            byte ^ s[usize::from(s[usize::from(i)].wrapping_add(s[usize::from(j)]))]
        })
        .collect()
}

#[test]
fn restore_modules_lob_encrypted_proc_fks_defaults_and_triggers() {
    use noelle_types::SqlValue::Int;

    let family_guid: [u8; 16] = [
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff,
        0x01,
    ];
    let mut b = vec![0; 8192];
    b[..9].copy_from_slice(b"MSSQLBAK\x02");
    frame(&mut b, 2126);

    // Boot page (page 9, type 13) with dbi_familyGUID at record offset 408
    let mut boot_rec = vec![0u8; 512];
    boot_rec[0] = 0x10;
    put(&mut boot_rec, 2, 500);
    boot_rec[408..424].copy_from_slice(&family_guid);
    page_typed(&mut b, 13, 9, 99, 0, vec![boot_rec]);

    // Objects: Parent table (700), Child table (701), Default (702), FK (703),
    // View (704), Encrypted Proc (705), LOB Proc (706), Disabled Trigger (707)
    let mk_obj = |id: u32, ty: &[u8; 2], parent: u32, status: u32, intprop: u16, label: &str| {
        let mut o = named(48, label);
        put_u32(&mut o, 4, id);
        put_u32(&mut o, 8, 1);
        put_u32(&mut o, 13, status);
        o[17..19].copy_from_slice(ty);
        put_u32(&mut o, 19, parent);
        put(&mut o, 24, usize::from(intprop));
        o
    };
    page(
        &mut b,
        10,
        34,
        1,
        vec![
            mk_obj(700, b"U ", 0, 0, 2, "Parent"),
            mk_obj(701, b"U ", 0, 0, 2, "Child"),
            mk_obj(702, b"D ", 700, 0, 2, "DF_Parent_note"),
            mk_obj(703, b"F ", 701, 0, 1, "FK_Child_Parent"),
            mk_obj(704, b"V ", 0, 0, 0, "v_parent"),
            mk_obj(705, b"P ", 0, 0x10000, 0, "p_secret"),
            mk_obj(706, b"P ", 0, 0, 0, "p_lob"),
            mk_obj(707, b"TR", 700, 0x800, 0, "tr_disabled"),
        ],
    );

    // Columns: Parent(id int not null, note varchar(20) not null), Child(id int, parent_id int)
    let mk_col = |tid: u32, colid: u32, xtype: u8, maxlen: usize, flags: u32, label: &str| {
        let mut c = named(45, label);
        put_u32(&mut c, 4, tid);
        put_u32(&mut c, 10, colid);
        c[14] = xtype;
        put(&mut c, 19, maxlen);
        put_u32(&mut c, 27, flags);
        c
    };
    page(
        &mut b,
        11,
        41,
        1,
        vec![
            mk_col(700, 1, 56, 4, 1, "id"),
            mk_col(700, 2, 167, 20, 1, "note"),
            mk_col(701, 1, 56, 4, 1, "id"),
            mk_col(701, 2, 56, 4, 1, "parent_id"),
        ],
    );

    // Partitions & allocation units for Parent (700) and Child (701)
    let mk_part = |pid: u32, tid: u32| {
        let mut p = vec![0u8; 57];
        p[0] = 16;
        put_u32(&mut p, 4, pid);
        put_u32(&mut p, 13, tid);
        p
    };
    let mk_au = |obj: u32, pid: u32| {
        let mut u = vec![0u8; 69];
        u[0] = 16;
        put_u32(&mut u, 6, obj);
        put(&mut u, 10, 256);
        u[12] = 1;
        put_u32(&mut u, 13, pid);
        u
    };
    page(&mut b, 12, 5, 0, vec![mk_part(800, 700), mk_part(801, 701)]);
    page(&mut b, 13, 7, 0, vec![mk_au(900, 800), mk_au(901, 801)]);

    // PK on Parent(id) + a statistics row (0x2002) that must be ignored
    let mut pk = named(39, "PK_Parent");
    put_u32(&mut pk, 4, 700);
    put_u32(&mut pk, 8, 1);
    put_u32(&mut pk, 12, 0x2b);
    let mut stat = named(39, "_WA_Sys_0001");
    put_u32(&mut stat, 4, 700);
    put_u32(&mut stat, 8, 2);
    put_u32(&mut stat, 12, 0x2002);
    page(&mut b, 14, 54, 1, vec![pk, stat]);

    let mut pk_key = vec![0u8; 28];
    pk_key[0] = 16;
    put_u32(&mut pk_key, 4, 700);
    put_u32(&mut pk_key, 8, 1);
    put_u32(&mut pk_key, 12, 1);
    put_u32(&mut pk_key, 16, 3);
    put_u32(&mut pk_key, 20, 1);
    put_u32(&mut pk_key, 24, 1);
    page(&mut b, 15, 55, 1, vec![pk_key]);

    // FK syssingleobjrefs (table 74, index 1): classes 0x1b, 0x1c, 0x1d
    let mk_ref = |class: u8, dep: u32, dsub: u32, indep: u32, isub: u32| {
        let mut r = vec![0u8; 28];
        r[0] = 0x10;
        put(&mut r, 2, 25);
        r[4] = class;
        put_u32(&mut r, 5, dep);
        put_u32(&mut r, 9, dsub);
        put_u32(&mut r, 13, indep);
        put_u32(&mut r, 17, isub);
        r
    };
    page(
        &mut b,
        16,
        74,
        1,
        vec![
            mk_ref(0x1b, 703, 0, 700, 1),
            mk_ref(0x1c, 703, 1, 701, 2),
            mk_ref(0x1d, 703, 1, 700, 1),
        ],
    );

    // LOB page (page 20, type 3 = TEXT_MIX_PAGE) holding two chunks for p_lob
    let lob_part1 = b"CREATE PROCEDURE dbo.p_lob AS ";
    let lob_part2 = b"SELECT 99 AS lob_val";
    page_typed(
        &mut b,
        3,
        20,
        60,
        1,
        vec![lob_data_record(lob_part1), lob_data_record(lob_part2)],
    );
    // BLOB_INLINE_ROOT (type 4, 2 links -> 12 + 24 = 36 bytes)
    let mut lob_ptr = vec![0u8; 36];
    lob_ptr[0] = 4;
    put_u32(&mut lob_ptr, 12, lob_part1.len() as u32);
    put_u32(&mut lob_ptr, 16, 20);
    put(&mut lob_ptr, 20, 1);
    put(&mut lob_ptr, 22, 0);
    put_u32(&mut lob_ptr, 24, (lob_part1.len() + lob_part2.len()) as u32);
    put_u32(&mut lob_ptr, 28, 20);
    put(&mut lob_ptr, 32, 1);
    put(&mut lob_ptr, 34, 1);

    // sysobjvalues (table 60, index 1)
    let enc_sql = "CREATE PROCEDURE dbo.p_secret WITH ENCRYPTION AS SELECT 777 AS secret_val";
    let enc_bytes = encrypt_for_test(&family_guid, 705, 1, enc_sql);
    page(
        &mut b,
        17,
        60,
        1,
        vec![
            sysobjval_row(702, 0, b"('ok')", false),
            sysobjval_row(704, 0, b"CREATE VIEW dbo.v_parent AS SELECT id, note FROM dbo.Parent", false),
            sysobjval_row(705, 1, &enc_bytes, false),
            sysobjval_row(706, 1, &lob_ptr, true),
            sysobjval_row(
                707,
                0,
                b"CREATE TRIGGER dbo.tr_disabled ON dbo.Parent AFTER INSERT AS RAISERROR('fired', 16, 1)",
                false,
            ),
        ],
    );

    frame(&mut b, 4174);
    let end = b.len().next_multiple_of(4096);
    b.resize(end + 12288, 0);
    for i in [4096, end, end + 8192] {
        b[i..i + 4].copy_from_slice(b"SFMB");
    }

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("full.bak");
    std::fs::write(&file, b).unwrap();

    let engine = Engine::new();
    let mut s = Session::new("master", "sa");
    let res = engine.execute(
        &mut s,
        &format!("RESTORE DATABASE full_db FROM DISK = '{}'", file.display()),
    );
    assert!(res.error.is_none(), "{:?}", res.error);

    // Default constraint works AND disabled trigger does NOT fire!
    let res = engine.execute(
        &mut s,
        "USE full_db; INSERT INTO dbo.Parent (id) VALUES (1)",
    );
    assert!(res.error.is_none(), "{:?}", res.error);

    // View returns the inserted row with default 'ok'
    let res = engine.execute(&mut s, "SELECT id, note FROM dbo.v_parent");
    assert!(res.error.is_none(), "{:?}", res.error);
    assert_eq!(
        res.result_sets[0].rows,
        vec![vec![Int(1), Text("ok".into())]]
    );

    // Foreign key enforces referential integrity (Msg 547)
    let bad_fk = engine.execute(
        &mut s,
        "INSERT INTO dbo.Child (id, parent_id) VALUES (1, 999)",
    );
    assert_eq!(bad_fk.error.map(|e| e.number), Some(547));

    // WITH ENCRYPTION procedure executes natively!
    let enc_res = engine.execute(&mut s, "EXEC dbo.p_secret");
    assert!(enc_res.error.is_none(), "{:?}", enc_res.error);
    assert_eq!(enc_res.result_sets[0].rows, vec![vec![Int(777)]]);

    // LOB-stored procedure executes natively!
    let lob_res = engine.execute(&mut s, "EXEC dbo.p_lob");
    assert!(lob_res.error.is_none(), "{:?}", lob_res.error);
    assert_eq!(lob_res.result_sets[0].rows, vec![vec![Int(99)]]);
}
