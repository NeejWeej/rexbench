-- Rex keys for Rexbench (a VS Code-style workbench in Rex). Loaded from ~/.config/rex/init.lua with
--   pcall(require, "rexbench-keys")
-- Cmd-Shift-F / Ctrl-Shift-F open "Search text", like VS Code, but only while
-- a workbench pane is focused; in any other pane the key goes through as usual.

local home = os.getenv("HOME") or ""
local ide = home .. "/.local/state/rexbench/bin/rexbench"

local function label_of(view, block_id)
  for _, win in ipairs((view or {}).windows or {}) do
    for _, layer in ipairs(win.layers or {}) do
      for _, block in ipairs(layer.blocks or {}) do
        if block.block_id == block_id then return block.label or "" end
      end
    end
  end
  return ""
end

local function ide_command(cmd)
  return function(ctx)
    if not ctx.block_id then return false end
    local view = rex.session.view{ session_id = ctx.session_id }
    if label_of(view, ctx.block_id):sub(1, 4) ~= "ide-" then return false end
    -- The server's own PATH lacks the user's tools (fzf, rg, ...).
    local path = home .. "/.local/share/mise/shims:" .. home .. "/.local/bin:" .. (os.getenv("PATH") or "")
    rex.exec.start({ ide, cmd }, {
      env = { REX_BLOCK = ctx.block_id, PATH = path },
      stdout = false, stderr = false, detach = true,
    })
    return true
  end
end

rex.bind("cmd+shift+f", ide_command("grep"))
rex.bind("ctrl+shift+f", ide_command("grep"))
