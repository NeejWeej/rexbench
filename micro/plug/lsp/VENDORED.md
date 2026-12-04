# Vendored micro LSP plugin

Source: https://github.com/AndCake/micro-plugin-lsp at commit
a3ed3a73b2f7576b1e2dc1ac3c98dfe695e6d05d (version 0.6.3), MIT license (see
LICENSE). README.md was left out.

Local patches, marked "rexbench patch":

- `main.lua`: start only the servers listed in `lsp.server` instead of also
  appending the plugin's built-in list (pylsp, gopls, deno, ...), which would
  try to start programs that are not installed.
- `actions.lua`: no default Alt-key shortcuts; the `ide` plugin binds keys.
