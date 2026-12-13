//! Shared Stage 0 image-format recipe. Population runs separately in the guest.

use fs_ext4_test_support::oracle;

pub(crate) fn format_casefold_fixture(image: &str, block_size: u32, strict: bool) {
    std::fs::File::create_new(image)
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
    let extended = format!(
        "encoding=utf8-12.1,hash_seed=a1b2c3d4-e5f6-7890-abcd-ef1234567890,lazy_itable_init=0,lazy_journal_init=0{}",
        if strict { ",encoding_flags=strict" } else { "" }
    );
    let out = oracle("mke2fs")
        .args(["-q", "-F", "-t", "ext4", "-b", &block_size.to_string(), "-I", "256", "-m", "0",
            "-U", "e4f1c0de-0000-4000-8000-00000000cf00", "-O",
            "none,has_journal,extent,64bit,dir_index,filetype,sparse_super,large_file,huge_file,metadata_csum,casefold",
            "-E", &extended, image])
        .output();
    assert!(
        out.status.success(),
        "mke2fs: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
