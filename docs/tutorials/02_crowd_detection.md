# Finding similar subsystems

Use `loct twins --subsystems` to find groups of files with similar roles.
This replaces the former `crowd` command.

```sh
loct scan
loct twins --subsystems
loct twins --help
```

Pick two candidates and run `loct slice <file>` on each. Compare their
exports, callers and dependencies. Similarity can be intentional, for example
when two implementations support different platforms. Check their tests and
runtime registration before consolidating them.
