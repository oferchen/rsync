//! Benchmark for splice/vmsplice zero-copy transfer paths.
//!
//! Compares three data movement strategies for writing file/buffer data
//! through a pipe (simulating the SSH stdio path):
//!
//! - `read_write_baseline` - standard `read(2)` + `write_all(2)` with a
//!   64 KiB buffer. This mirrors the existing sender code path.
//! - `splice_transfer` - `splice(file_fd, pipe) + splice(pipe, dest_fd)`
//!   zero-copy path via [`fast_io::splice::SplicePipe`].
//! - `vmsplice_transfer` - `vmsplice(buf, pipe) + splice(pipe, dest_fd)`
//!   for transferring an in-memory buffer to a file without userspace copy.
//!
//! Cross-platform: the meaningful code is gated to Linux. On other targets
//! the bench compiles to an empty criterion main so that
//! `cargo bench -p fast_io --bench splice_pipe` does not fail to build on
//! macOS or Windows. CI runs the meaningful benches on Linux only.
//!
//! Run with: `cargo bench -p fast_io --bench splice_pipe`

use criterion::{Criterion, criterion_group, criterion_main};

#[cfg(target_os = "linux")]
fn bench_splice_pipe(c: &mut Criterion) {
    use std::fs::File;
    use std::io::PipeWriter;
    use std::io::{Read, Write};
    use std::thread;

    use criterion::{BenchmarkId, Throughput};
    use std::hint::black_box;
    use tempfile::NamedTempFile;

    /// Payload sizes exercised by the bench. 64 KiB matches the default
    /// Linux pipe buffer; 1 MiB and 16 MiB stress the loop and the multiplex
    /// max-payload boundary respectively.
    const SIZES: &[(&str, usize)] = &[
        ("64KB", 64 * 1024),
        ("1MB", 1024 * 1024),
        ("16MB", 16 * 1024 * 1024),
    ];

    /// Buffer size used by the read/write baseline. Mirrors the chunk size
    /// that oc-rsync's existing sender path uses for whole-file transfers.
    const BUFFER_SIZE: usize = 64 * 1024;

    fn create_payload(size: usize) -> NamedTempFile {
        let mut file = test_support::create_named_tempfile();
        let chunk: Vec<u8> = (0..BUFFER_SIZE).map(|i| (i % 251) as u8).collect();
        let mut remaining = size;
        while remaining > 0 {
            let n = remaining.min(BUFFER_SIZE);
            file.write_all(&chunk[..n]).expect("write payload");
            remaining -= n;
        }
        file.flush().expect("flush payload");
        file
    }

    /// Creates a pipe whose read end is drained by a thread so the pipe
    /// never fills; returns the write end.
    fn make_drained_pipe() -> (PipeWriter, thread::JoinHandle<()>) {
        let (mut reader, writer) = std::io::pipe().expect("pipe(2)");
        let drain = thread::spawn(move || {
            std::io::copy(&mut reader, &mut std::io::sink()).expect("drain pipe");
        });
        (writer, drain)
    }

    /// Drives the read/write baseline once. Reads `payload` from start to end
    /// into a 64 KiB buffer and writes it through `writer` (a pipe).
    fn run_read_write(payload: &NamedTempFile, mut writer: PipeWriter) {
        let mut src = File::open(payload.path()).expect("open payload");
        let mut buffer = vec![0u8; BUFFER_SIZE];
        loop {
            match src.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    writer.write_all(&buffer[..n]).expect("write_all");
                    black_box(n);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => panic!("read failed: {e}"),
            }
        }
    }

    let mut group = c.benchmark_group("splice_pipe");
    group.sample_size(10);

    for &(label, size) in SIZES {
        let payload = create_payload(size);
        group.throughput(Throughput::Bytes(size as u64));
        group.bench_with_input(
            BenchmarkId::new("read_write_baseline", label),
            &(),
            |b, ()| {
                b.iter_with_setup(make_drained_pipe, |(writer_fd, drain)| {
                    run_read_write(&payload, writer_fd);
                    drain.join().expect("drain thread");
                });
            },
        );
    }

    // splice(2) bench: file -> splice -> pipe -> splice -> dest file.
    if fast_io::splice::is_splice_available() {
        for &(label, size) in SIZES {
            let payload = create_payload(size);
            group.throughput(Throughput::Bytes(size as u64));
            group.bench_with_input(BenchmarkId::new("splice_transfer", label), &(), |b, ()| {
                b.iter_with_setup(
                    || {
                        let src = File::open(payload.path()).expect("open payload");
                        (src, test_support::create_named_tempfile())
                    },
                    |(src, dest)| {
                        let n = fast_io::splice::try_splice_to_file(&src, dest.as_file(), size)
                            .expect("splice_to_file");
                        black_box(n);
                    },
                );
            });
        }

        // vmsplice(2) bench: in-memory buffer -> vmsplice -> pipe -> splice -> dest file.
        for &(label, size) in SIZES {
            let buf: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            group.throughput(Throughput::Bytes(size as u64));
            group.bench_with_input(
                BenchmarkId::new("vmsplice_transfer", label),
                &(),
                |b, ()| {
                    b.iter_with_setup(test_support::create_named_tempfile, |dest| {
                        let n = fast_io::splice::try_vmsplice_to_file(&buf, dest.as_file())
                            .expect("vmsplice_to_file");
                        black_box(n);
                    });
                },
            );
        }
    } else {
        eprintln!("splice(2) not available on this kernel - skipping splice/vmsplice benches");
    }

    group.finish();
}

#[cfg(not(target_os = "linux"))]
fn bench_splice_pipe(c: &mut Criterion) {
    use std::hint::black_box;

    // splice(2) is Linux-only. Define an empty group on other targets so the
    // criterion harness still emits a report and the bench binary compiles.
    let mut group = c.benchmark_group("splice_pipe");
    group.sample_size(10);
    group.bench_function("noop_non_linux", |b| {
        b.iter(|| black_box(0u64));
    });
    group.finish();
}

criterion_group!(splice_pipe, bench_splice_pipe);
criterion_main!(splice_pipe);
