// A hard-link group member's check stats its destination once, and only the
// copy in that same step may reuse the result. A parked member is linked
// later, so its link must stat the destination again.
//
// upstream: generator.c:1782 stats each entry once; a member parked at
// generator.c:2253-2258 is linked by hlink.c:510-570 finish_hard_link(),
// which hard_link_one() and maybe_hard_link() run against the name as it
// stands then.

#[cfg(unix)]
mod batch_hlink_member_stat {
    use std::cell::RefCell;
    use std::os::unix::fs::MetadataExt;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::batch::{BatchConfig, BatchFlags, BatchMode, BatchWriter};
    use crate::local_copy::executor::set_before_waiting_link;
    use protocol::CompatibilityFlags;

    const COMPAT_FLAGS: CompatibilityFlags = CompatibilityFlags::INC_RECURSE
        .union(CompatibilityFlags::SAFE_FILE_LIST)
        .union(CompatibilityFlags::AVOID_XATTR_OPTIMIZATION)
        .union(CompatibilityFlags::CHECKSUM_SEED_FIX)
        .union(CompatibilityFlags::INPLACE_PARTIAL_DIR)
        .union(CompatibilityFlags::VARINT_FLIST_FLAGS);

    /// A parked member whose destination appears between its check and its
    /// link is itemized against that name as it is then (hlink.c:541-566
    /// itemizes an existing name against its own stat) and still ends up
    /// linked to the carrier. A link that reused the check's "missing" stat
    /// would compare against the carrier and hide the size change.
    #[test]
    fn a_parked_member_links_against_its_destination_as_it_is_then() {
        let temp = tempdir().expect("tempdir");
        let src = temp.path().join("src");
        fs::create_dir_all(src.join("a")).expect("mkdir");
        fs::create_dir_all(src.join("b")).expect("mkdir");
        fs::write(src.join("a/x"), b"shared\n").expect("write");
        fs::hard_link(src.join("a/x"), src.join("b/x")).expect("link");
        let dst = temp.path().join("dst");

        let config = BatchConfig::new(
            BatchMode::Write,
            temp.path().join("batch").to_string_lossy().into_owned(),
            32,
        )
        .with_compat_flags(COMPAT_FLAGS.bits() as i32)
        .with_checksum_seed(1);
        let mut writer = BatchWriter::new(config).expect("batch writer");
        writer
            .write_header(BatchFlags {
                recurse: true,
                preserve_hard_links: true,
                ..Default::default()
            })
            .expect("batch header");
        let writer = Arc::new(Mutex::new(writer));
        let options = LocalCopyOptions::default()
            .recursive(true)
            .hard_links(true)
            .collect_events(true)
            .batch_writer(Some(Arc::clone(&writer)));

        let changed = Rc::new(RefCell::new(Vec::new()));
        let seen = Rc::clone(&changed);
        set_before_waiting_link(Some(Box::new(move |destination: &Path| {
            fs::write(destination, b"appeared meanwhile, longer\n").expect("plant");
            seen.borrow_mut().push(destination.to_path_buf());
        })));
        let mut operand = src.into_os_string();
        operand.push("/");
        let run = LocalCopyPlan::from_operands(&[operand, dst.clone().into_os_string()])
            .expect("plan")
            .execute_with_report(LocalCopyExecution::Apply, options);
        set_before_waiting_link(None);
        let report = run.expect("batch-writing copy");

        let changed = changed.borrow();
        assert_eq!(changed.len(), 1, "exactly one member was parked and linked later");
        let parked = changed[0].strip_prefix(&dst).expect("below dst");
        let row = report
            .records()
            .iter()
            .find(|record| record.relative_path() == parked)
            .unwrap_or_else(|| panic!("no row for {} in {:?}", parked.display(), report.records().iter().map(|r| (r.relative_path().to_path_buf(), r.action().clone())).collect::<Vec<_>>()));
        assert_eq!(row.action(), &LocalCopyAction::HardLink);
        assert!(
            row.change_set().size_changed(),
            "the row must compare against the file that appeared, not the carrier"
        );
        let a = fs::metadata(dst.join("a/x")).expect("a/x");
        let b = fs::metadata(dst.join("b/x")).expect("b/x");
        assert_eq!(
            (a.dev(), a.ino()),
            (b.dev(), b.ino()),
            "{} must be linked to the carrier, not left as the file that appeared",
            changed[0].display()
        );
        assert_eq!(a.nlink(), 2);
        assert_eq!(fs::read(dst.join("a/x")).expect("read"), b"shared\n");
    }
}
