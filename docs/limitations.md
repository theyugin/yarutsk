# Limitations

- **Integer range**: integers are stored as 64-bit signed (`i64`). Values outside `[-9223372036854775808, 9223372036854775807]` are loaded as strings.
- **Underscore separators**: `1_000` is not parsed as an integer — it is loaded as the string `"1_000"` (and round-tripped faithfully as such).
- **Blank line cap**: at most 255 blank lines before any entry are tracked; runs longer than that are clamped to 255 on load.
- **Block only by default**: the emitter writes block-style YAML. Flow containers (`{...}` / `[...]`) from the source are preserved if they were already flow-style, but there is no option to force everything to flow on dump.
- **Memory per document**: each individual document must fit in memory. Input is read in 8 KiB chunks, while the parsed node graph for a completed document remains resident. For large multi-document streams use `iter_load_all` / `iter_loads_all`; `dump_all` likewise consumes and emits its input incrementally.
- **Deep indentation size**: nesting itself is handled with explicit work stacks, but block-style output grows with both document size and indentation depth. Extremely deep block documents can therefore produce very large output.
- **YAML version**: the scanner implements YAML 1.1 boolean/null coercion (`yes`/`no`/`on`/`off`/`~`). Most YAML 1.2-only documents load correctly, but inputs that rely on strict YAML 1.2 semantics may differ.
- **Duplicate keys**: like a Python `dict`, a key that appears more than once is kept once, with the last value, at its first-seen position. Aliases to an anchor that is declared more than once in a document, and aliases that end up before their declaration because of this, are dumped as their resolved value instead of `*name`.
- **Self-referential aliases**: an alias inside the node it is anchored to (`&x [*x]`) resolves to `null`, not to a recursive structure; the `*x` spelling is preserved on dump.
