use criterion::{Criterion, Throughput, black_box, criterion_group, criterion_main};
use kati::strutil::{skip_until, word_scanner};

fn criterion_benchmark(c: &mut Criterion) {
    let word = "frameworks/base/docs/html/tv/adt-1/index.jd ";
    let s = word.repeat(400000 / word.len());

    {
        let mut group = c.benchmark_group("word_scanner");
        group.throughput(Throughput::Bytes(s.len() as u64));
        group.bench_function("paths_400k_collect", |b| {
            b.iter(|| black_box(word_scanner(black_box(s.as_bytes())).collect::<Vec<&[u8]>>()))
        });
        group.bench_function("paths_400k_count", |b| {
            b.iter(|| black_box(word_scanner(black_box(s.as_bytes())).count()))
        });

        let short_words = "-Wall -Wextra -O2 -fPIC -Iinclude -DNDEBUG -std=c++20 ".repeat(200);
        group.throughput(Throughput::Bytes(short_words.len() as u64));
        group.bench_function("short_words_10k_collect", |b| {
            b.iter(|| {
                black_box(word_scanner(black_box(short_words.as_bytes())).collect::<Vec<&[u8]>>())
            })
        });
        group.finish();
    }

    {
        let mut group = c.benchmark_group("skip_until");
        let shell_delims = b"\"$\\`";
        let many_delims = b"\"$\\`!@#%";

        group.throughput(Throughput::Bytes(s.len() as u64));
        group.bench_function("4bytes_400k_no_match", |b| {
            b.iter(|| black_box(skip_until(black_box(s.as_bytes()), black_box(shell_delims))))
        });
        group.bench_function("8bytes_400k_no_match", |b| {
            b.iter(|| black_box(skip_until(black_box(s.as_bytes()), black_box(many_delims))))
        });

        let short_input = b"frameworks/base/docs/html/tv/adt-1/index.jd --flag=value $HOME";
        group.throughput(Throughput::Bytes(short_input.len() as u64));
        group.bench_function("4bytes_62b_hit_near_end", |b| {
            b.iter(|| {
                black_box(skip_until(
                    black_box(short_input.as_slice()),
                    black_box(shell_delims),
                ))
            })
        });
        group.bench_function("8bytes_62b_hit_near_end", |b| {
            b.iter(|| {
                black_box(skip_until(
                    black_box(short_input.as_slice()),
                    black_box(many_delims),
                ))
            })
        });
        group.finish();
    }
}

criterion_group!(benches, criterion_benchmark);
criterion_main!(benches);
