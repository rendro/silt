---
title: "Editor Setup"
section: "Guide"
order: 5
description: "Configure Neovim, VS Code, and other editors to use silt's LSP server for diagnostics, hover types, completion, and formatting."
---

# Editor Setup

Silt ships with an LSP server and Vim/Neovim syntax highlighting.

## LSP Server

Start the language server with:

```sh
silt lsp
```

The server communicates over stdin/stdout using the standard LSP protocol.
As the protocol has it, it ends with status 0 after the editor's
`shutdown` request and `exit`, and with 1 when the session ends without
a shutdown: an `exit` that comes first, or an editor that goes away.

A buffer that was never saved (`untitled:Untitled-1`) is checked as a
file of its own, outside any package. It reads no file on disk; it can
import another unsaved buffer whose name ends in `.silt`
(`import helper` for `untitled:helper.silt`).

The server fetches nothing: opening a folder runs no git and connects
to no host. A git dependency of the project that is not in silt's cache
yet is an error on its line of `silt.toml`,
"not fetched: run `silt check`" ("not fetched or not pinned in
silt.lock: run `silt check`" when silt.lock pins no commit for it);
`silt check` (or `silt run`, `silt test`) fetches it and pins its
commit, or says why it cannot (a project it refuses gets no silt.lock).
One whose URL silt.lock writes another way than `silt.toml` (for the
same repository) is an error there too, "silt.lock writes the URL of
dependency `dep` another way than silt.toml"; `silt check` writes it
as `silt.toml` does and keeps the commit silt.lock pins.

### Supported Features

| Feature | Description |
|---------|-------------|
| **Diagnostics** | Lex, parse, and type errors on every edit |
| **Hover** | Show inferred type for any expression (`K` in nvim); a function as signature help writes it (`fn shapes.area(s: Shape) -> Float`), a record field with its record (`Todo.line: Int`), a variant, a method and a field where they are declared as where they are used, a `type a` parameter as one; on an imported module, which package it is of and where that package comes from (a path, or a git URL with its tag and commit, as `silt.lock` has it); on the name of a function that calls itself, or of one of a group that call each other, its stack verdict: constant stack, depth follows the data (and the parameter it descends on), or deep (not checked); on a method that calls a method of its own trait: not checked (trait call) |
| **Go to definition** | Jump to where a function, `let`, type, variant, trait, method, record field or local is declared; from an import or a module's alias to the module's file, from an item of `import m.{ f }` to `f` (`gd`) |
| **Go to type definition** | Jump from a value to the definition of its type |
| **Go to implementation** | Jump from a trait to its impls, or from a trait method (where it is declared, defined or called) to its definition in each impl |
| **Completion** | Locals first, then the file's own definitions and what it imports, then builtins, then keywords; only the keywords the place can hold, and not the name the `let` being written binds. In `import`, the builtin modules, the project's modules and its dependencies. After a dot, the fields of whatever expression stands before it, or the methods and variants of the type, type variable, trait or module. In the braces of a record literal, update or pattern, the fields not written yet |
| **Signature help** | Parameter names and types while typing a call |
| **Document symbols** | Outline of all declarations in the file |
| **Workspace symbol search** | Find any definition across the entire workspace by name |
| **Formatting** | Format via the existing `silt fmt` formatter |
| **Find references** | Locate every use of a definition, a trait method, a record field or a local across the workspace, and of a module's alias in its file. A field is found by its record type: `x` of `P` is not `x` of `Q` |
| **Document highlight** | Highlight every occurrence of the symbol under the cursor in the active file |
| **Rename** | Rename a definition, a trait method, a record field, a local or a module's alias and update every reference (`<leader>rn`). A field written alone is written out: renaming the field `x` makes `P { x, .. }` into `P { new: x, .. }`. A field's name is also its key in the text `json` writes and in what `json` and `toml` read, and it is shown when the record is printed, so a rename of a field changes those too. A rename from a package of a path dependency is made in every file of that package, open or not. Not renamed: silt's own names and the fields of its types, the fields of a type of another package, a name that a file of a fetched git dependency holds (rename it in its repository), a public name of a package that a package outside the open folder depends on by path (open a folder that holds both), and a module's name, which is its file's. The editor's rename prompt already says why a name cannot be renamed. A rename after which any name would mean something else, or the program would have a new error, is refused with the reason, and so is one to a name that a local holds in a file that imports the name, where the local would hide the import |
| **Code actions** | Quick fixes offered for the diagnostics under the cursor |
| **Inlay hints** | Inferred types for `let`-bindings and unannotated parameters rendered as inline hints |
| **Folding ranges** | Editor-driven code folding for blocks, records, and match arms |
| **Selection ranges** | Smart syntax-aware expand/shrink selection |
| **Semantic tokens** | Token classification for richer editor highlighting |

## Neovim

### Minimal setup (built-in LSP)

Add to your `init.lua`:

```lua
-- Register .silt filetype
vim.filetype.add({ extension = { silt = 'silt' } })

-- Load syntax highlighting from silt's editors directory
vim.opt.runtimepath:append('/path/to/silt/editors/vim')

-- Start LSP on silt files
vim.api.nvim_create_autocmd('FileType', {
  pattern = 'silt',
  callback = function()
    vim.lsp.start({
      name = 'silt',
      cmd = { 'silt', 'lsp' },
      -- The package's directory (where silt.toml is); a file outside a
      -- package gets the server too. vim.fs.root needs Neovim 0.10.
      root_dir = vim.fs.root(0, { 'silt.toml', '.git' }),
    })
  end,
})
```

### Recommended keymaps

```lua
vim.api.nvim_create_autocmd('LspAttach', {
  callback = function(ev)
    local opts = { buffer = ev.buf }
    vim.keymap.set('n', 'gd', vim.lsp.buf.definition, opts)
    vim.keymap.set('n', 'K', vim.lsp.buf.hover, opts)
    vim.keymap.set('n', '<leader>fm', vim.lsp.buf.format, opts)
    vim.keymap.set('n', '<leader>fs', '<cmd>Telescope lsp_document_symbols<cr>', opts)
    vim.keymap.set('n', '[d', vim.diagnostic.goto_prev, opts)
    vim.keymap.set('n', ']d', vim.diagnostic.goto_next, opts)
    vim.keymap.set('i', '<C-s>', vim.lsp.buf.signature_help, opts)
  end,
})
```

### Format on save

```lua
vim.api.nvim_create_autocmd('BufWritePre', {
  pattern = '*.silt',
  callback = function()
    vim.lsp.buf.format({ async = false })
  end,
})
```

Without the language server, an editor can pipe the buffer through
`silt fmt -`, which reads the program from stdin and writes the
formatted program to stdout, and through `silt check -` (add
`--format json` for diagnostics a plugin can read), which names the
buffer `<stdin>` in what it reports. Each diagnostic of the JSON form
has its file and its start and end as `line`, `col`, `end_line` and
`end_col`, counted from 1 as the terminal shows them; a file that could
not be read is at line 1, column 1.

### Completion (nvim-cmp)

Install [nvim-cmp](https://github.com/hrsh7th/nvim-cmp) with the
`cmp-nvim-lsp` source for automatic completion from the LSP.

## VS Code

A dedicated VS Code extension lives in `editors/vscode/`. It bundles a
TextMate grammar for syntax highlighting and bootstraps `silt lsp` as a
language server. Because the extension launches the same server, it
inherits every advertised capability: diagnostics, hover, go-to-definition,
go-to-type-definition, go-to-implementation, completion, signature help,
document symbols, workspace symbol search, formatting, find references,
document highlight, rename, code actions, inlay hints, folding ranges,
selection ranges, and semantic tokens.

Build and install it locally:

```bash
cd editors/vscode
npm install
npm run compile
```

Then either package it as a VSIX:

```bash
npx vsce package
code --install-extension silt-vscode-0.1.0.vsix
```

…or symlink it into your extensions directory:

```bash
ln -s "$(pwd)" ~/.vscode/extensions/silt-lang.silt-vscode-0.1.0
```

Reload VS Code and open any `.silt` file — the extension activates on
`onLanguage:silt` and spawns the language server over stdio.

Settings:

- `silt.serverPath` (default `silt`) — path to the `silt` binary used as
  the language server. Set this if `silt` is not on your `PATH`.
- `silt.trace.server` — controls LSP message tracing (`off` | `messages`
  | `verbose`).

If you'd rather use a generic LSP client extension without the bundled
grammar, configure it to run `silt lsp` for the `silt` language id.

## Syntax Highlighting

Vim/Neovim syntax files are shipped in `editors/vim/`:

- `editors/vim/syntax/silt.vim` — full syntax highlighting
- `editors/vim/ftdetect/silt.vim` — filetype detection

Add to your runtimepath:

```lua
vim.opt.runtimepath:append('/path/to/silt/editors/vim')
```

### What's highlighted

- Keywords (`fn`, `let`, `match`, `type`, etc.)
- Builtins (`println`, `panic`, `Ok`, `Err`, `Some`, `None`, etc.)
- Module names before `.` (`list`, `string`, `map`, etc.)
- Comments (`--` line and `{- -}` block, nestable)
- Strings with `{interpolation}` and escape sequences
- Triple-quoted raw strings (`"""..."""`)
- Numbers (int and float)
- Operators (`|>`, `->`, `..`, `?`, `^`, etc.)
- Function, type, and trait names after their keyword
