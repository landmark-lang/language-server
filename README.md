# Landmark language server

This standalone Rust project implements LSP over stdio. The VS Code extension launches the native server bundled for the extension host. The server links the sibling compiler's frontend library. Its editor index stays available during a semantic check and when the source cannot be parsed.

The index selects the hosted or core prelude per package. Unsafe functions retain their qualifiers in completion, hover and signature help. Semantic checks diagnose calls outside an unsafe scope without compiling or loading C code. The native build validates the header and links the providers.

## Callback inference

An anonymous function can omit parameter and return annotations when the surrounding code supplies enough information. Hover over a callback parameter or one of its uses to see its inferred type. Go to Definition leads back to the parameter. The foreground index follows declared callback shapes, receiver arguments and generic substitutions during incomplete edits. The compiler worker checks the complete program, including overloads, constraints and return paths.

## Thread diagnostics

The server links the compiler's entry and payload checks for `Thread::start` and its isolated specialization for `parallel`. The frontend records which member sites were checked on a pool worker. When a body is also checked as an ordinary function or through another project entry, the restricted completion set takes precedence. A resolved `thread_start` directly in a global initializer receives `LSP-THREAD-INIT` because the runtime rejects the operation with `EBUSY`. The editor never starts user threads.

The same check validates `SharedRef[T]` and `AtomicRef[T]` payloads before publication. It rejects nested loop-local handles and requires an explicit destination lifetime when materializing shared strings and arrays. Scalar reads are available to isolated workers. `OnceLock[T]` can be passed to dedicated threads, while `OnceCell[T]` remains local to one loop.

For ABI 7 locks the server infers `MutexGuard[T]`, `RwLockReadGuard[T]` and `RwLockWriteGuard[T]` in callbacks. Only the exclusive guards support `set(value)`. All three try methods return optional guards.

## Build and test

Keep `compiler`, `std`, `lib`, `language-server` and `vscode-extension` alongside each other. From this directory, use a current stable Rust toolchain.

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
LMK_HOME="$(cd .. && pwd)" cargo run --locked -- --stdio
```

The last command waits for an LSP client. The binary accepts `--version`. Only LSP frames go to stdout in a server session. The private `--check-snapshot` worker reads a JSON job on stdin and returns graph results on stdout.

Set `LMK_HOME` to the absolute installation directory of Landmark in the process launching the server. The standard library is read from `$LMK_HOME/std` and its entry point is `$LMK_HOME/std/std.lmk`. If the variable is missing or invalid, the server warns once and keeps local syntax, completion and navigation available. The VS Code client can also discover the installation through a login shell or an installed compiler. Use **Landmark: Restart Language Server** to resolve it again. The standalone server reads its own process environment directly.

When editing the standard library itself, the server recognizes a source tree by its `std.lmk` and `lmk/core.lmk` files. Within that tree, a file's relative path determines its reserved namespace and `std:` imports resolve against the same checkout. Ordinary packages still use the installed SDK, even in the same workspace.

Send workspace folders or a root URI during initialization. Installed packages default to `$LMK_HOME/lib`. An absolute `initializationOptions.packageLibrary` overrides `LMK_LIB`, which overrides that default.

The SDK supplies the prelude. Git and local path dependencies use the same project lock as the CLI. Run `lmc get --locked` to restore a missing Git snapshot. For an intentional change to a local path dependency, run `lmc get` to refresh its digest. The server follows verified development paths outside the workspace and rechecks open documents when the lock changes. Installed dependencies keep their own versioned namespace identities. The server reads package manifests and verifies an existing `lmk.lock` through the compiler library. It never installs packages, invokes a native compiler, runs build hooks or writes checksums, generated code or binaries. Mandatory Landmark `comptime` evaluation runs in the worker using the compiler's interpreter.

## Editing and scheduling

1. `main.rs` owns the stdio loop, open versions, pending requests and diagnostic publication. `text.rs` converts byte offsets to half-open UTF-16 ranges and applies edit batches atomically. Opens and saves are immediate. A 75 ms typing delay coalesces consecutive changes.
2. `analysis.rs` indexes declarations, receiver types, imports and lexical scopes directly from frontend tokens. `diagnostics.rs` handles delimiter recovery and parser diagnostics. Very deep, long or oversized inputs skip the foreground recursive parser. The fast pass bounds cascades, and the background pass checks the full source.
3. `workspace.rs` resolves direct imports for immediate completion and navigation. `project.rs` locates the source root and package manifest. The prelude comes from `std.lmk`. Open buffers take precedence over disk, including in imported modules.
4. `scheduler.rs` uses Tokio to manage asynchronous subprocess I/O, cancellation and timeouts. Each generation owns a disposable child. Replacing a job cancels the old child. Only the current generation can publish results. Ordinary edits recheck every cached root that read the file. Changes to import paths, opened files, manifests, locks or watched sources trigger rediscovery.
5. `check.rs` discovers package sources, checks entry points first and visits remaining files independently. Rayon uses at most four workers for independent graphs. Each graph has its own parser, AST arena, type registry and evaluator. The read-only parser provider handles recursive imports from the exact overlay. Original buffers are parsed first. Only a rejected buffer can receive synthetic member names or closing delimiters in scratch text. Offsets are projected back to the user's buffer. The package entry is included for single-file windows so generic specializations remain visible. Test roots share `lmc test` discovery and harness validation without executing a suite.
6. The compiler's `emitter::check` shares declaration resolution, concrete specialization, conversions, visibility, lifetime rules and mandatory staging with builds. It records inferred types, selected declarations and available members, and resumes after failed statements. Independent declarations and concrete methods receive diagnostics even if unused. Generic bodies are checked at their concrete instantiations. Valid graphs pass through the same final layout and reflection checks as a hosted build. Secondary source spans become related diagnostic locations.
7. `features.rs` uses compiler results for chained member suggestions, overloaded definitions and hover types. While a check is pending, queries wait up to 220 ms for typed results, then use the lexical index. A cancellation request removes its pending query. The outline is always available independently.
8. `inference.rs` follows declared fields, methods, owner parameters and `Self` through partial chains. It checks writes and calls against the lexical binding and shares the compiler's access rules. It leaves ambiguous overloads for the compiler. Indexed results fill gaps during edits and in generic bodies without concrete uses.
9. `format.rs` passes the client's indentation settings to the compiler frontend's `formatter::format_source`, the same formatter used by `lmc fmt`. The frontend preserves comments and line endings and re-lexes the result before the server offers a UTF-16 edit. A malformed delimiter or a changed token cancels the edit.

10. `documentation.rs` reads leading `///` lines and `/** … */` blocks from the gaps between lexer tokens. The index retains Markdown, parameter names and signatures when it releases the tokens for closed dependencies. Hover, completion and signature help all use the same declaration locations. A blank source line, trailing comment or ordinary comment breaks the association.

## Documentation and signature help

Write Markdown before a declaration and its attributes. Use `@param name description` for each parameter and `@returns description` for a result. Fenced examples keep their text. Parameter descriptions also appear on local parameter hovers.

The server advertises `textDocument/signatureHelp` on opening parentheses and commas. It skips completed nested calls, generic arguments, array literals and closure bodies while finding the argument under the cursor. The implicit `this` receiver is omitted. The compiler's selected overload takes precedence. Before a semantic result arrives the index can narrow overloads using arity and exact literal types. Signature help retains the other visible overloads.

The index treats `this`, `mut this` and `comptime this` as instance receivers. A named first parameter such as `comptime n: int` leaves a method static. The server keeps the compile-time requirement in imported declarations and displays it in hover, completion and signature help. Only explicit arguments advance the active parameter. For an unfinished call such as `"{0}".format(__local, [n]).`, the index follows a result type shared by the compile-time and runtime overloads. The compiler resolves the actual declaration and checks whether the receiver is known.

## Boundaries and verification

Incomplete input may have only lexical information until enough of the graph parses. The worker has a 30-second deadline. Failures leave editing functional and are reported to the client. Native ABI compatibility, C compilation, linking and runtime behavior still require a build. The VSIX contains the native server and client. All standard library sources come from the local Landmark installation.

The Rust tests cover malformed prefixes, Unicode edits, project overlays, diagnostics after the old size and count thresholds, cache invalidation, generic inference, access restrictions, overloads, lifetime contexts, staged failures and a real stdio session. The extension's `test/extension.cjs` runs in a VS Code Extension Development Host and checks user-visible behavior, including unopened files and restart.
