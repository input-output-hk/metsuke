//! The Key Roster as the server reads it: loaded loudly, re-read when the file
//! changes, and never emptied by a failed re-read (ADR 0011).

use std::path::Path;

use metsuke_server::roster::Roster;
use metsuke_wire::envelope::{PoolId, SubmissionKey};
use metsuke_wire::hex;

mod support;
use support::{pool_of, registered_hex, test_key, test_leios_key};

/// A roster file naming `keys` for `pool`, at a fixed chain position.
fn write_roster(path: &Path, pool: PoolId, keys: &[&SubmissionKey]) {
    let listed: Vec<String> = keys
        .iter()
        .map(|key| format!("\"{}\"", registered_hex(key)))
        .collect();
    let text = format!(
        r#"{{"epoch": 42, "slot": 907200, "pools": {{"{pool}": [{}]}}}}"#,
        listed.join(", "),
        pool = hex::encode(pool.as_hash())
    );
    std::fs::write(path, text).expect("the roster writes");
}

/// Replace the roster the way a generator must: write the new one beside it,
/// then rename over it, so no reader ever sees a partial file. The replacement
/// is stamped with the mtime of the file it replaces, which is what a server
/// comparing timestamps would read as "nothing changed".
fn swap_roster(path: &Path, pool: PoolId, keys: &[&SubmissionKey]) {
    let was = std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .expect("the roster being replaced is readable");
    let next = path.with_extension("json.next");
    write_roster(&next, pool, keys);
    std::fs::File::options()
        .write(true)
        .open(&next)
        .and_then(|file| file.set_modified(was))
        .expect("the replacement takes the mtime of what it replaces");
    assert_eq!(
        std::fs::metadata(&next).unwrap().len(),
        std::fs::metadata(path).unwrap().len(),
        "the two rosters are the same length, which is what makes the stamp equal"
    );
    std::fs::rename(&next, path).expect("the roster is swapped by rename");
}

fn public_key(key: &SubmissionKey) -> metsuke_wire::leios::LeiosPublicKey {
    metsuke_wire::leios::LeiosPublicKey::from_bytes(
        &hex::decode::<96>(&key.public_key_hex()).expect("96 bytes of hex"),
    )
    .expect("a signing key's own public half")
}

#[test]
fn a_roster_registers_the_key_it_lists_for_the_pool_it_lists_it_under() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("roster.json");
    let pool = pool_of(&test_key());
    let key = test_leios_key(1);
    write_roster(&path, pool, &[&key]);

    let roster = Roster::load(&path).unwrap();

    assert!(roster.registers(pool, &public_key(&key)));
    assert_eq!(roster.position(), (42, 907200));
}

#[test]
fn a_key_the_roster_does_not_list_for_that_pool_is_not_registered() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("roster.json");
    let pool = pool_of(&test_key());
    write_roster(&path, pool, &[&test_leios_key(1)]);
    let roster = Roster::load(&path).unwrap();

    // The right key under the wrong pool, and the wrong key under the right
    // one. Neither is a registration.
    assert!(!roster.registers(pool, &public_key(&test_leios_key(2))));
    assert!(!roster.registers(
        pool_of(&support::other_key()),
        &public_key(&test_leios_key(1))
    ));
}

/// The writer lists the registered key and the announced one together, which is
/// what makes a rotation land before the epoch boundary (ADR 0011).
#[test]
fn a_pool_may_have_more_than_one_key_listed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("roster.json");
    let pool = pool_of(&test_key());
    write_roster(&path, pool, &[&test_leios_key(1), &test_leios_key(2)]);

    let roster = Roster::load(&path).unwrap();

    assert!(roster.registers(pool, &public_key(&test_leios_key(1))));
    assert!(roster.registers(pool, &public_key(&test_leios_key(2))));
}

/// The rotation, as the server meets it: the file is rewritten under a running
/// server and the next submission is judged against what it now says.
///
/// The swap is a rename, which is what a writer must do (ADR 0011). The
/// replacement is given the mtime and the length of the one it replaces, so
/// this fails for any server that decides "unchanged" from those alone.
#[test]
fn a_roster_swapped_under_the_server_is_read_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("roster.json");
    let pool = pool_of(&test_key());
    write_roster(&path, pool, &[&test_leios_key(1)]);
    let roster = Roster::load(&path).unwrap();
    assert!(roster.registers(pool, &public_key(&test_leios_key(1))));

    swap_roster(&path, pool, &[&test_leios_key(2)]);

    assert!(roster.registers(pool, &public_key(&test_leios_key(2))));
    assert!(
        !roster.registers(pool, &public_key(&test_leios_key(1))),
        "the retired key is refused as soon as the roster stops listing it"
    );
}

/// A writer caught halfway through must not empty the roster: refusing every
/// pool is a worse answer than answering from the file that did parse.
#[test]
fn a_roster_that_stops_parsing_keeps_the_one_already_loaded() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("roster.json");
    let pool = pool_of(&test_key());
    write_roster(&path, pool, &[&test_leios_key(1)]);
    let roster = Roster::load(&path).unwrap();

    std::fs::write(&path, "{\"epoch\": 43, \"slot\"").expect("half a file writes");

    assert!(roster.registers(pool, &public_key(&test_leios_key(1))));
    assert_eq!(
        roster.position(),
        (42, 907200),
        "still the roster that read"
    );
}

#[test]
fn a_roster_that_cannot_be_read_at_startup_is_a_startup_failure() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nothing.json");

    let error = Roster::load(&missing).unwrap_err().to_string();

    assert!(error.contains("nothing.json"), "got: {error}");
}

#[test]
fn a_roster_key_that_is_not_a_key_is_refused_at_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("roster.json");
    let pool = pool_of(&test_key());
    let text = format!(
        r#"{{"epoch": 1, "slot": 2, "pools": {{"{pool}": ["{}"]}}}}"#,
        "ab".repeat(192),
        pool = hex::encode(pool.as_hash())
    );
    std::fs::write(&path, text).unwrap();

    let error = Roster::load(&path).unwrap_err().to_string();

    assert!(error.contains(&pool.to_bech32()), "got: {error}");
}

/// A roster listing the compressed key, as the ledger answered before leios
/// rc-2026w49, is one written off a chain that no longer exists. Refused, and
/// the refusal names the length it wanted.
#[test]
fn a_roster_listing_a_compressed_key_is_refused_at_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("roster.json");
    let pool = pool_of(&test_key());
    let text = format!(
        r#"{{"epoch": 1, "slot": 2, "pools": {{"{pool}": ["{}"]}}}}"#,
        test_leios_key(1).public_key_hex(),
        pool = hex::encode(pool.as_hash())
    );
    std::fs::write(&path, text).unwrap();

    let error = Roster::load(&path).unwrap_err().to_string();

    assert!(error.contains(&pool.to_bech32()), "got: {error}");
    assert!(error.contains("expected 192"), "got: {error}");
}

/// Two hex spellings of one pool cannot both be the chain's answer, and taking
/// the last one silently drops a pool's keys: it can no longer submit, and
/// nothing said so. `hex::decode` takes upper and lower case alike, so a
/// `HashMap` keyed by the text cannot rule this out.
#[test]
fn a_roster_naming_one_pool_twice_is_refused_at_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("roster.json");
    let pool = pool_of(&test_key());
    let lower = hex::encode(pool.as_hash());
    let upper = lower.to_uppercase();
    assert_ne!(lower, upper, "the fixture pool id has hex letters in it");
    let text = format!(
        r#"{{"epoch": 1, "slot": 2, "pools": {{
             "{lower}": ["{first}"],
             "{upper}": ["{second}"]
           }}}}"#,
        first = registered_hex(&test_leios_key(1)),
        second = registered_hex(&test_leios_key(2)),
    );
    std::fs::write(&path, text).unwrap();

    let error = Roster::load(&path).unwrap_err().to_string();

    assert!(error.contains(&pool.to_bech32()), "got: {error}");
    assert!(error.contains("twice"), "got: {error}");
    // Both spellings, because which two entries collided is what the writer's
    // author has to look at.
    assert!(error.contains(&upper), "got: {error}");
}

/// A roster that goes missing keeps answering from the one already loaded, for
/// the reason a half-written one does: emptying it would refuse every pool.
/// Every lookup still re-reads, because a roster that comes back has to be
/// picked up; what is held back is the line, not the attempt, and
/// `an_unreadable_roster_is_reported_once_and_not_once_per_request` counts the
/// lines against a running server.
#[test]
fn a_roster_that_goes_missing_keeps_answering_from_the_one_loaded() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("roster.json");
    let pool = pool_of(&test_key());
    write_roster(&path, pool, &[&test_leios_key(1)]);
    let roster = Roster::load(&path).unwrap();
    let key = public_key(&test_leios_key(1));

    std::fs::remove_file(&path).expect("the roster is removed under the server");

    for _ in 0..100 {
        assert!(
            roster.registers(pool, &key),
            "the loaded roster is still the answer"
        );
    }
    assert_eq!(roster.position(), (42, 907200));
}
