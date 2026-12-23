# Working on Loctree

Run `loct context` from the repository root to locate the relevant modules.
Use `loct slice PATH` to inspect dependencies and `loct impact PATH`
to check consumers before changing a public interface.

Run `cargo fmt --all -- --check` and `cargo test --workspace`.
Include a focused regression test for behavior changes. Use synthetic
examples in fixtures and document any platform requirements.
