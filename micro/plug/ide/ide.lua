VERSION = "0.1.0"

-- Glue between micro and the `ide` Rex workbench script.
local micro = import("micro")
local config = import("micro/config")
local shell = import("micro/shell")
local buffer = import("micro/buffer")
local os = import("os")
local filepath = import("path/filepath")
local ioutil = import("io/ioutil")
local time = import("time")

local function ide(args)
    local bin = os.Getenv("IDE_BIN")
    if bin == "" then
        micro.InfoBar():Error("IDE_BIN is not set; start micro with `ide`")
        return
    end
    shell.JobSpawn(bin, args, nil, nil, nil)
end

local function gotoLine(bp, line, col)
    if line and line > 0 then
        bp.Cursor:GotoLoc(buffer.Loc(math.max((col or 1) - 1, 0), line - 1))
        bp:Center()
    end
end

-- ideopen PATH [LINE] [COL]: switch to PATH's tab if open, else open it.
function ideopen(bp, args)
    if #args < 1 then return end
    local path = args[1]
    local abs = filepath.Abs(path)
    local line = tonumber(args[2] or "0")
    local col = tonumber(args[3] or "0")

    local tabs = micro.Tabs()
    for i = 1, #tabs.List do
        local tab = tabs.List[i]
        for j = 1, #tab.Panes do
            local pane = tab.Panes[j]
            if pane.Buf ~= nil and pane.Buf.AbsPath == abs then
                tabs:SetActive(i - 1)
                tab:SetActive(j - 1)
                gotoLine(pane, line, col)
                return
            end
        end
    end

    local buf, err = buffer.NewBufferFromFile(path)
    if err ~= nil then
        micro.InfoBar():Error(tostring(err))
        return
    end
    local cur = micro.CurPane()
    local split = #micro.CurTab().Panes > 1
    local scratch = cur.Buf.Path == "" and not cur.Buf:Modified() and cur.Buf:Size() == 0
    if split and cur.Buf.Path ~= "" then
        -- Side-by-side view: replace the file in the split last clicked.
        if cur.Buf:Modified() then cur.Buf:Save() end
        cur:OpenBuffer(buf)
    elseif scratch then
        cur:OpenBuffer(buf)
    else
        cur:AddTab()
        micro.CurPane():OpenBuffer(buf)
    end
    gotoLine(micro.CurPane(), line, col)
end

-- Go to definition (through the lsp plugin), remembering where we came
-- from so idebak can return there.
local backStack = {}

local function backLabel()
    local spot = backStack[#backStack]
    if spot == nil then return "" end
    local name = spot.path
    local wd = os.Getwd()
    if wd ~= nil and name:sub(1, #wd + 1) == wd .. "/" then name = name:sub(#wd + 2) end
    return filepath.Base(name) .. ":" .. tostring(spot.y + 1)
end

-- Share "how many steps back, and to where" with the buttons pane, so its
-- Go back button can light up.
local function publishBack()
    local state, block = os.Getenv("IDE_STATE"), os.Getenv("REX_BLOCK")
    if state == "" or block == "" then return end
    local dir = state .. "/back"
    os.MkdirAll(dir, 448)
    ioutil.WriteFile(dir .. "/" .. block:gsub("^block:", ""),
        tostring(#backStack) .. "\t" .. backLabel() .. "\n", 420)
end

-- Right side of the status bar: the way back after a jump, else shortcuts.
function hint(buf)
    if #backStack == 0 then return "Ctrl-P open · Ctrl-G git · F12 definition" end
    return "◀ Ctrl-B back to " .. backLabel()
end

function idedef(bp, args)
    local goDef = lsp ~= nil and lsp.definitionAction or nil
    if goDef == nil then
        micro.InfoBar():Error("Go to definition needs the lsp plugin")
        return
    end
    if bp.Buf:FileType() ~= "python" then
        micro.InfoBar():Message("Go to definition works in Python files")
        return
    end
    local c = bp.Buf:GetActiveCursor()
    table.insert(backStack, {path = bp.Buf.AbsPath, x = c.X, y = c.Y})
    if #backStack > 100 then table.remove(backStack, 1) end
    publishBack()
    goDef(bp)
    micro.InfoBar():Message("Went to the definition. To return: Ctrl-B, or the ◀ Back button (top left)")
end

function ideback(bp, args)
    local spot = table.remove(backStack)
    if spot == nil then
        micro.InfoBar():Message("Nothing to go back to")
        return
    end
    publishBack()
    ideopen(bp, {spot.path, tostring(spot.y + 1), tostring(spot.x + 1)})
    if #backStack > 0 then
        micro.InfoBar():Message("Back. Ctrl-B again goes back to " .. backLabel())
    else
        micro.InfoBar():Message("Back where you started")
    end
end

-- Left of the status bar: is what you see saved? In plain words.
function saved(buf)
    if buf.Path == "" then return "New file" end
    if buf:Modified() then return "● NOT SAVED YET" end
    local info, err = os.Stat(buf.AbsPath)
    if err ~= nil then return "● NOT SAVED YET" end
    return "✓ Saved " .. info:ModTime():Format("15:04:05")
end

-- File history: just before you start changing a file, keep a copy of the
-- saved version (at most every 2 minutes per file). The File history button
-- lists these copies and can put one back. See `ide history`.
local copiedAt, wasModified = {}, {}

local function keepCopy(path)
    local state = os.Getenv("IDE_STATE")
    if state == "" then return end
    local info, err = os.Stat(path)
    if err ~= nil or info:IsDir() or info:Size() > 2000000 then return end
    local data, rerr = ioutil.ReadFile(path)
    if rerr ~= nil then return end
    local dir = state .. "/history/" .. (path:gsub("/", "%%"))
    os.MkdirAll(dir, 448)
    ioutil.WriteFile(dir .. "/" .. time.Now():Format("20060102-150405"), data, 384)
end

local function watchChanges(buf)
    if buf.Path == "" then return end
    local path, modified = buf.AbsPath, buf:Modified()
    if modified and not wasModified[path] then
        local now = time.Now():Unix()
        if (copiedAt[path] or 0) + 120 <= now then
            copiedAt[path] = now
            keepCopy(path)
        end
    end
    wasModified[path] = modified
end

-- Tell the IDE which file this editor shows, so the file tree can follow it.
local lastShown = nil
function onAnyEvent()
    local bp = micro.CurPane()
    if bp == nil or bp.Buf == nil then return end
    watchChanges(bp.Buf)
    local path = bp.Buf.AbsPath
    if path == lastShown then return end
    lastShown = path
    local state, block = os.Getenv("IDE_STATE"), os.Getenv("REX_BLOCK")
    if state ~= "" and block ~= "" then
        os.MkdirAll(state .. "/current", 448)
        ioutil.WriteFile(state .. "/current/" .. block:gsub("^block:", ""), path .. "\n", 420)
    end
    if path ~= "" then ide({"_reveal", path}) end
end

-- Move the file in the current tab into a new editor pane on the right.
function idepopout(bp, args)
    local path = bp.Buf.AbsPath
    if bp.Buf.Path == "" then
        micro.InfoBar():Message("Open a file first")
        return
    end
    local tabs = micro.Tabs().List
    if #tabs == 1 and #bp:Tab().Panes == 1 then
        micro.InfoBar():Message("This file already has the pane to itself. Use Side by side for a second pane")
        return
    end
    if bp.Buf:Modified() then bp:Save() end
    local c = bp.Buf:GetActiveCursor()
    local line, col = tostring(c.Y + 1), tostring(c.X + 1)
    bp:Quit()
    ide({"split", path, line, col})
end

function idepalette(bp, args) ide({"palette"}) end
function idegrep(bp, args) ide({"grep"}) end
function idegit(bp, args) ide({"git"}) end
function ideterm(bp, args) ide({"term"}) end
function ideproblems(bp, args) ide({"problems"}) end
function idehelp(bp, args) ide({"help"}) end

function init()
    micro.SetStatusInfoFn("ide.hint")
    micro.SetStatusInfoFn("ide.saved")
    config.MakeCommand("ideopen", ideopen, config.NoComplete)
    config.MakeCommand("idepopout", idepopout, config.NoComplete)
    config.MakeCommand("idepalette", idepalette, config.NoComplete)
    config.MakeCommand("idegrep", idegrep, config.NoComplete)
    config.MakeCommand("idegit", idegit, config.NoComplete)
    config.MakeCommand("ideterm", ideterm, config.NoComplete)
    config.MakeCommand("ideproblems", ideproblems, config.NoComplete)
    config.MakeCommand("idehelp", idehelp, config.NoComplete)
    config.MakeCommand("idedef", idedef, config.NoComplete)
    config.MakeCommand("ideback", ideback, config.NoComplete)
    publishBack()
end

-- Lint Python on save with ruff and ty, through `ide lint` (uses uvx if
-- they are not installed).
function postinit()
    local bin = os.Getenv("IDE_BIN")
    if linter == nil or bin == "" then return end
    -- micro ships a "ruff" linter that needs ruff on PATH; use ours instead.
    linter.removeLinter("ruff")
    linter.makeLinter("ide-ruff", "python", bin, {"lint", "ruff", "%f"}, "%f:%l:%c: %m")
    linter.makeLinter("ide-ty", "python", bin, {"lint", "ty", "%f"}, "%f:%l:%c: %m")
end
