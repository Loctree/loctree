# Structural query checks

The runner checks dependency paths, symbol definitions, unused exports,
cycles, environment reads and search coverage against this checkout and
the fixtures in `loctree-rs/tests/fixtures`.

Run from the repository root with Python 3 and Cargo.

```sh
cargo build --bin loct
python3 evals/grep-impossible/run.py --list
LOCT_BIN="$PWD/target/debug/loct" python3 evals/grep-impossible/run.py
```

The first Python command lists the questions. The second runs the assertions
and prints the binary used and the result for each question. A nonzero
exit indicates a failed check. Set `LOCT_BIN` to an absolute path if
Cargo uses a different target directory.
