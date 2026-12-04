-- One left click in the main column opens a file in the IDE editor or enters
-- a folder. Clicks in the left (parent) column keep yazi's default: go up.
function Current:click(event, up)
	if up or event.is_middle then
		return
	end
	local file = self._folder.window[event.y - self._area.y + 1]
	if not file then
		return
	end
	ya.emit("reveal", { file.url })
	if file.cha.is_dir then
		ya.emit("enter", {})
	else
		ya.emit("open", {})
	end
end

-- Drag the line between the two columns (parent folder | current folder) to
-- make either one wider. The width is remembered for next time.
local ratio_file = (os.getenv("IDE_STATE") or "") .. "/tree-ratio"
local resizing = false
local hovering = false

local function load_ratio()
	local ok, f = pcall(io.open, ratio_file, "r")
	if not ok or not f then
		return
	end
	local p = tonumber(f:read("*l") or "")
	f:close()
	if p and p >= 5 and p <= 90 then
		rt.mgr.ratio = { p, 100 - p, 0 }
	end
end

local function save_ratio(x, w)
	local ok, f = pcall(io.open, ratio_file, "w")
	if ok and f then
		f:write(tostring(math.floor(100 * x / w + 0.5)), "\n")
		f:close()
	end
end

local function border_x(area)
	local r = rt.mgr.ratio
	local all = r[1] + r[2] + r[3]
	return area.x + math.floor(area.w * r[1] / all)
end

local root_click, root_drag, root_move = Root.click, Root.drag, Root.move

local function near_border(root, event)
	return tostring(cx.layer) == "mgr" and math.abs(event.x - border_x(root._area)) <= 1
end

-- Show that the line can be dragged: a grip in its middle, and the whole line
-- lit up (with a hint) while the mouse is on it or dragging it.
local rail_redraw = Rail.redraw
function Rail:redraw()
	if self._id ~= "rail-left" then
		return rail_redraw(self)
	end
	local a = self._area
	local lit = hovering or resizing
	local line_style = lit and ui.Style():fg("yellow"):bold() or th.mgr.border_style
	local out = {
		ui.Bar(ui.Edge.LEFT):area(a):symbol(lit and "┃" or th.mgr.border_symbol):style(line_style),
	}
	if a.h >= 5 then
		local mid = a.y + math.floor(a.h / 2) - 1
		out[#out + 1] = ui.Text({ ui.Line("┃"), ui.Line("┃"), ui.Line("┃") })
			:area(ui.Rect { x = a.x, y = mid, w = 1, h = 3 })
			:style(lit and line_style or ui.Style():fg("gray"))
		if hovering and not resizing then
			local label = ui.Line(" ⟷ drag ")
			out[#out + 1] = label
				:area(ui.Rect { x = a.x + 1, y = mid + 1, w = math.min(label:width(), math.max(0, self._chunks[2].w - 1)), h = 1 })
				:style(ui.Style():fg("black"):bg("yellow"))
		end
	end
	return out
end

function Root:move(event)
	local now = near_border(self, event)
	if now ~= hovering then
		hovering = now
		ui.render()
	end
	return root_move and root_move(self, event)
end

function Root:click(event, up)
	if up and resizing then
		resizing = false
		ui.render()
		local r = rt.mgr.ratio
		save_ratio(r[1], r[1] + r[2])
		return
	end
	if not up and near_border(self, event) then
		resizing = true
		ui.render()
		return
	end
	return root_click(self, event, up)
end

function Root:drag(event)
	if not resizing then
		return root_drag(self, event)
	end
	local a = self._area
	local x = math.max(4, math.min(event.x - a.x, a.w - 8))
	rt.mgr.ratio = { x, a.w - x, 0 }
	ya.emit("app:resize", {})
end

load_ratio()
