# Standalone remux consumer (LQ7)

Independent Rust binary crate outside the `sapflow` workspace demonstrating
public-API reuse of `sapflow-core` (`StreamPath`) and `sapflow-hls` (`TsIngest`,
`Muxer`, `MuxerConfig`, `playlist::multivariant`, `playlist::media`,
`playlist::RuleCheck`, `mpegts_kit`) with zero copied server internals.

## Usage

```sh
cargo run --manifest-path examples/standalone-remux-consumer/Cargo.toml --target-dir target -- --self-test
cargo run --manifest-path examples/standalone-remux-consumer/Cargo.toml --target-dir target -- input.ts /tmp/hls-out
cargo test --manifest-path examples/standalone-remux-consumer/Cargo.toml --target-dir target
```
