RegisterNetEvent('chat:send', function(text)
    if type(text) ~= 'string' then return end
    text = text:gsub('[%c]', '')
    if #text == 0 or #text > 200 then return end
    TriggerClientEvent('chat:message', -1, { from = source, name = GetPlayerName(source), text = text })
end)

RegisterNetEvent('chat:me', function(action)
    if type(action) ~= 'string' or #action == 0 or #action > 120 then return end
    TriggerClientEvent('chat:message', -1, { from = source, name = GetPlayerName(source), text = ('* %s %s'):format(GetPlayerName(source), action:gsub('[%c]', '')) })
end)

AddEventHandler('playerJoining', function(name)
    Player(source).state.role = 'civilian'
    GlobalState.lastJoiner = name
    print(('%s (#%d) joined'):format(name, source))
end)

AddEventHandler('playerDropped', function(reason)
    print(('player #%d left: %s'):format(source, reason))
end)

AddEventHandler('onResourceStart', function(name)
    GlobalState.serverName = '6M Demo'
    print(('resource %s started'):format(name))
end)

AddStateBagChangeHandler(nil, nil, function(bag, key, value)
    print(('state %s.%s = %s'):format(bag, key, tostring(value)))
end)
