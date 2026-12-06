-- Rexbench native Rex plugin.
-- Works on both Rex Mac App 1.0+ and Linux servers by binding keys via Lua callbacks
-- (`client.key.forward`) AND registering `rex.action` entries for the command palette.
--
-- Workflows:
--   - Cmd+Shift+E : Toggle File Tree in ANY Rex tab (follows your terminal's directory)
--   - Cmd+Shift+B : Wrap THIS current tab around your running terminal as a full workbench
--                   (keeps your running terminal session in the bottom slot!)
--   - Cmd+Shift+O : Quick Open file or > command
--   - Cmd+Shift+F : Project-wide text search
--   - Cmd+Shift+G : Built-in Git diff, stage & commit
--   - Cmd+S / Cmd+Z / Shift+Cmd+Z / Option+Cmd+F / Cmd+F / Cmd+W / Shift+Cmd+T / Cmd+D / Cmd+/
--     inside Rexbench editors (context-aware: delegates Cmd+W/D/F/Shift+T back to native Rex
--     client actions outside rb-editor so zero Rex shortcuts are shadowed!)

local M = {}
M.bin = nil
M.rex_bin = nil

local TERMINAL = "com.superlogical.terminal"
local SIDEBAR = "rb-files"
local EDITOR = "rb-editor"

local function home()
  return os.getenv("HOME") or ""
end

local function rexbench_bin(opts)
  return (opts and opts.bin) or M.bin or (home() .. "/.local/bin/rexbench")
end

local function full_path()
  local h = home()
  local mac_rex = h .. "/Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS"
  return h .. "/.local/bin:"
    .. h .. "/.local/share/mise/shims:"
    .. h .. "/.cargo/bin:"
    .. mac_rex .. ":/Applications/Rex.app/Contents/MacOS:/opt/homebrew/bin:/usr/local/bin:"
    .. (os.getenv("PATH") or "")
end

local function exec_env(ctx, opts)
  local env = {
    REX_BLOCK = (ctx and ctx.block_id) or "",
    PATH = full_path(),
    HOME = home(),
  }
  if ctx and ctx.session_id then
    env.REX_SESSION = ctx.session_id
  end
  local tmp = os.getenv("TMPDIR")
  if tmp and tmp ~= "" then
    env.TMPDIR = tmp
  end
  local rbin = (opts and opts.rex_bin) or M.rex_bin
  if rbin and rbin ~= "" then
    env.REXBENCH_REX_BIN = rbin
  end
  return env
end

local function sess_args(ctx, tbl)
  tbl = tbl or {}
  if ctx and ctx.session_id then
    tbl.session_id = ctx.session_id
  end
  return tbl
end

local function block_info(ctx, block_id)
  local res = rex.session.list_blocks(sess_args(ctx))
  for _, b in ipairs(res and res.blocks or {}) do
    if b.block_id == block_id then return b end
  end
end

local function is_rb(label)
  return label and (label:sub(1, 3) == "rb-" or label:sub(1, 4) == "ide-")
end

local function sidebar_in(ctx, window_id)
  local res = rex.session.list_blocks(sess_args(ctx))
  for _, b in ipairs(res and res.blocks or {}) do
    if b.window_id == window_id and b.label == SIDEBAR and b.placement == "placed" then
      return b.block_id
    end
  end
end

local function terminal_in(ctx, window_id, preferred)
  local res = rex.session.list_blocks(sess_args(ctx))
  local fallback
  for _, b in ipairs(res and res.blocks or {}) do
    if b.window_id == window_id and b.placement == "placed"
       and not is_rb(b.label) and b.creator_name == TERMINAL then
      if b.block_id == preferred then return b.block_id end
      fallback = fallback or b.block_id
    end
  end
  return fallback
end

local function layout_root(ctx, window_id, fallback)
  local view = rex.session.view(sess_args(ctx))
  for _, w in ipairs(view and view.windows or {}) do
    if w.window_id == window_id then
      for _, layer in ipairs(w.layers or {}) do
        if layer.kind == "tiled" and layer.layout then
          local l = layer.layout
          return (l.split and l.split.split_id) or l.block_id or fallback
        end
      end
    end
  end
  return fallback
end

local function cwd_of(block_id)
  local p = rex.block.call(TERMINAL, "process", { block_id = block_id })
  if p and p.foreground and p.foreground.cwd then return p.foreground.cwd end
  if p and p.ancestors and p.ancestors[1] then return p.ancestors[1].cwd end
  return home()
end

local function sidebar_split(node, sb)
  if not node or not node.split then return nil end
  local s = node.split
  if s.direction == "horizontal" and s.before and s.before.block_id == sb then return s end
  return sidebar_split(s.before, sb) or sidebar_split(s.after, sb)
end

local function first_block(node)
  if node.block_id then return node.block_id end
  return first_block(node.split.before)
end

local function resize_sidebar(ctx, delta, opts)
  local focused = ctx.block_id and block_info(ctx, ctx.block_id)
  if not focused then return false end
  local sb = sidebar_in(ctx, focused.window_id)
  if not sb then return false end
  local view = rex.session.view(sess_args(ctx))
  for _, w in ipairs(view and view.windows or {}) do
    if w.window_id == focused.window_id then
      for _, layer in ipairs(w.layers or {}) do
        local s = layer.kind == "tiled" and sidebar_split(layer.layout, sb)
        if s then
          local ratio = math.max(opts.min_width or 0.14,
                        math.min(opts.max_width or 0.55, (s.ratio or 0.27) + delta))
          rex.session.resize_pane(sess_args(ctx, {
            direction = "horizontal",
            before_block_id = sb,
            after_block_id = first_block(s.after),
            ratio = ratio,
          }))
          return true
        end
      end
    end
  end
  return false
end

function M.setup(opts)
  opts = opts or {}
  local bin = rexbench_bin(opts)

  local function open_sidebar(ctx, focused, extra)
    local win = focused.window_id
    local anchor = terminal_in(ctx, win, focused.block_id)
    local cwd = cwd_of(anchor or focused.block_id)
    local cmd = { bin, "_sidebar" }
    for _, a in ipairs(extra or {}) do cmd[#cmd + 1] = a end
    if anchor then
      cmd[#cmd + 1] = "--follow"
      cmd[#cmd + 1] = anchor
    end
    cmd[#cmd + 1] = cwd
    local res, err = rex.session.new_split(sess_args(ctx, {
      anchor_id = layout_root(ctx, win, focused.block_id),
      direction = "horizontal",
      side = "before",
      ratio = opts.width or 0.27,
      focus = true,
      layout = {
        block = {
          flavor = TERMINAL .. ".shell",
          label = SIDEBAR,
          options = {
            command = cmd,
            cwd = cwd,
            shell = "none",
            env = (function()
              local e = { PATH = full_path(), REXBENCH_ROOT = cwd }
              local rbin = (opts and opts.rex_bin) or M.rex_bin
              if rbin and rbin ~= "" then e.REXBENCH_REX_BIN = rbin end
              return e
            end)(),
            exit = { on_completion = true, quick_exit_threshold_ms = 0 },
          },
        },
      },
    }))
    if err then error(err, 0) end
    return res
  end

  local function toggle_sidebar(ctx)
    local focused = ctx.block_id and block_info(ctx, ctx.block_id)
    if not focused then return false end
    local existing = sidebar_in(ctx, focused.window_id)
    if existing and existing ~= focused.block_id then
      rex.session.focus_block(sess_args(ctx, { block_id = existing }))
      return true
    elseif existing then
      rex.call("block.close", sess_args(ctx, { block_id = existing }))
      return true
    end
    open_sidebar(ctx, focused)
    return true
  end

  local function run_subcmd(subcmd, ctx)
    if not ctx.block_id then return false end
    rex.exec.start({ bin, subcmd }, {
      env = exec_env(ctx, opts),
      stdout = false,
      stderr = false,
      detach = true,
    })
    return true
  end

  local function toggle_workbench(ctx)
    if not ctx.block_id then return false end
    local cwd = cwd_of(ctx.block_id)
    rex.exec.start({ bin, "toggle", cwd }, {
      env = exec_env(ctx, opts),
      stdout = false,
      stderr = false,
      detach = true,
    })
    return true
  end

  local function reload_workbench(ctx)
    if not ctx.block_id then return false end
    rex.exec.start({ bin, "reload" }, {
      env = exec_env(ctx, opts),
      stdout = false,
      stderr = false,
      detach = true,
    })
    return true
  end

  -- Register command-palette actions
  rex.action{
    name = "rexbench_sidebar",
    title = "Rexbench: Toggle File Tree",
    description = "Open, focus, or close the Rexbench project tree beside this terminal",
    keywords = "rexbench files tree explorer sidebar git",
    run = function(ctx) return toggle_sidebar(ctx) end,
  }
  rex.action{
    name = "rexbench_wrap",
    title = "Rexbench: Toggle Workbench in This Tab",
    description = "Wrap or unwrap the current tab around your running terminal (keeps live chat/shell intact)",
    keywords = "rexbench wrap unwrap toggle attach detach here terminal workbench ide",
    run = function(ctx) return toggle_workbench(ctx) end,
  }
  rex.action{
    name = "rexbench_reload",
    title = "Rexbench: Reload Workbench Panes",
    description = "Restart sidebar and editor panes with the latest binary while keeping your terminal alive",
    keywords = "rexbench reload restart update panes",
    run = function(ctx) return reload_workbench(ctx) end,
  }
  rex.action{
    name = "rexbench_find",
    title = "Rexbench: Quick Open File",
    description = "Fuzzy-find any project file (with :line jump) or run a command",
    keywords = "rexbench find open file fuzzy palette",
    run = function(ctx) return run_subcmd("palette", ctx) end,
  }
  rex.action{
    name = "rexbench_search",
    title = "Rexbench: Search Text in Project",
    description = "Search text across the project with clickable file-type and regex filters",
    keywords = "rexbench search grep ripgrep text find",
    run = function(ctx) return run_subcmd("grep", ctx) end,
  }
  rex.action{
    name = "rexbench_git",
    title = "Rexbench: Git Changes & Commit",
    description = "Inspect diffs, stage/unstage files, and commit",
    keywords = "rexbench git diff commit stage",
    run = function(ctx) return run_subcmd("git", ctx) end,
  }
  rex.action{
    name = "rexbench_new",
    title = "Rexbench: Open New Workbench Tab",
    description = "Open a fresh Rex tab with Files, Editor, and Terminal",
    keywords = "rexbench ide workbench new tab",
    run = function(ctx)
      local cwd = ctx.block_id and cwd_of(ctx.block_id) or home()
      rex.exec.start({ bin, "new", cwd }, {
        env = exec_env(ctx, opts),
        stdout = false,
        stderr = false,
        detach = true,
      })
      return true
    end,
  }

  local step = opts.step or 0.04
  rex.action{
    name = "rexbench_wider",
    title = "Rexbench: Sidebar Wider",
    keywords = "rexbench tree resize width grow",
    repeats = true,
    run = function(ctx) return resize_sidebar(ctx, step, opts) end,
  }
  rex.action{
    name = "rexbench_narrower",
    title = "Rexbench: Sidebar Narrower",
    keywords = "rexbench tree resize width shrink",
    repeats = true,
    run = function(ctx) return resize_sidebar(ctx, -step, opts) end,
  }

  -- Context-aware editor shortcuts:
  -- 1. Keys that overlap with Rex's built-in Mac defaults MUST use `rex.action` +
  --    `rex.client.queue(...)` fallback because `rex.bind(key, fn)` (`client.key.forward`)
  --    shadows lower bindings even when `fn` returns `false`.
  -- 2. Keys that conflict with macOS system defaults (`Cmd+H` Hide App, `Option+Z` text)
  --    are intentionally NOT bound globally (use `Option+Cmd+F` / `Ctrl+H` for Replace and
  --    the `Wrap` pill for soft wrap).
  if opts.editor_keys ~= false then
    local function send_editor_key(ctx, k)
      rex.call("block.event", sess_args(ctx, {
        block_id = ctx.block_id,
        event = { type = "key", payload = {
          key = k[1], mods = k[3], consumed_mods = "", text = "",
          unshifted_codepoint = k[2], composing = false, action = "press",
        } },
      }))
    end

    local delegated_keys = {
      {
        combo = "cmd+w",
        name = "rexbench_close",
        title = "Rexbench: Close Editor Tab (or Pane)",
        key = { "key_w", 119, "super" },
        fallback = "client.close",
      },
      {
        combo = "shift+cmd+t",
        name = "rexbench_reopen",
        title = "Rexbench: Reopen Closed Editor Tab (or Undo Close)",
        key = { "key_t", 116, "shift+super" },
        fallback = "session.undo_close",
      },
      {
        combo = "cmd+f",
        name = "rexbench_find_in_pane",
        title = "Rexbench: Find in Editor (or Terminal)",
        key = { "key_f", 102, "super" },
        fallback = "client.find.open",
      },
      {
        combo = "cmd+d",
        name = "rexbench_dup_or_split",
        title = "Rexbench: Duplicate Line (or Split Pane Right)",
        key = { "key_d", 100, "super" },
        fallback = "pane.split.right",
      },
    }
    for _, spec in ipairs(delegated_keys) do
      rex.action{
        name = spec.name,
        title = spec.title,
        keywords = "rexbench editor " .. spec.fallback,
        run = function(ctx)
          local b = ctx.block_id and block_info(ctx, ctx.block_id)
          if b and b.label == EDITOR then
            send_editor_key(ctx, spec.key)
            return true
          end
          rex.client.queue(spec.fallback)
          return true
        end,
      }
      rex.bind(spec.combo, spec.name)
    end

    -- Non-conflicting editor shortcuts (unused by Rex defaults)
    local editor_only_keys = {
      ["cmd+s"]       = { "key_s",     115, "super" },
      ["cmd+z"]       = { "key_z",     122, "super" },
      ["shift+cmd+z"] = { "key_z",     122, "shift+super" },
      ["alt+cmd+f"]   = { "key_h",     104, "super" },
      ["cmd+/"]       = { "key_slash",  47, "super" },
    }
    for combo, k in pairs(editor_only_keys) do
      rex.bind(combo, function(ctx)
        local b = ctx.block_id and block_info(ctx, ctx.block_id)
        if not (b and b.label == EDITOR) then return false end
        send_editor_key(ctx, k)
        return true
      end)
    end
  end

  -- Bind global keys as Lua callbacks (`client.key.forward`) so Rex Mac App 1.0.0+
  -- reliably forwards them to the server!
  if opts.key ~= false then
    rex.bind(opts.key or "cmd+shift+e", function(ctx) return toggle_sidebar(ctx) end)
  end
  if opts.wrap_key ~= false then
    rex.bind(opts.wrap_key or "cmd+shift+b", function(ctx) return toggle_workbench(ctx) end)
  end
  if opts.find_key ~= false then
    rex.bind(opts.find_key or "cmd+shift+o", function(ctx) return run_subcmd("palette", ctx) end)
  end
  if opts.search_key ~= false then
    rex.bind(opts.search_key or "cmd+shift+f", function(ctx) return run_subcmd("grep", ctx) end)
    rex.bind("ctrl+shift+f", function(ctx) return run_subcmd("grep", ctx) end)
  end
  if opts.git_key ~= false then
    rex.bind(opts.git_key or "cmd+shift+g", function(ctx) return run_subcmd("git", ctx) end)
  end
  if opts.wider_key ~= false then
    rex.bind(opts.wider_key or "ctrl+cmd+right", function(ctx) return resize_sidebar(ctx, step, opts) end)
  end
  if opts.narrower_key ~= false then
    rex.bind(opts.narrower_key or "ctrl+cmd+left", function(ctx) return resize_sidebar(ctx, -step, opts) end)
  end
end

return M
