local config = import('micro/config')

-- rexbench patch: no default shortcuts (Option keys type characters
-- on macOS); the ide plugin binds its own keys.
local commands = {
	['hover'] = { action = hoverAction, shortcut = nil },
	['definition'] = { action = definitionAction, shortcut = nil },
	['lspcompletion'] = { action = completionAction, shortcut = nil },
	['format'] = { action = formatAction, shortcut = nil },
	['references'] = { action = referencesAction, shortcut = nil },
}

function defineActions() 
	for k, v in pairs(commands) do
		config.MakeCommand(k, v.action, config.NoComplete)
		if v.shortcut then
			config.TryBindKey(v.shortcut, "command:" .. k, false)
		end
	end
end
