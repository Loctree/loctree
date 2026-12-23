# TypeScript ambient declarations

This fixture contrasts global declarations, module augmentation and namespaces
in `.d.ts` files with ordinary exports in `regular-exports.ts`.

```sh
# From the repository root
loct dead tools/fixtures/typescript-ambient
```

Check whether the findings distinguish declarations supplied by the environment
from runtime code. Look at each source file before interpreting a missing import.
