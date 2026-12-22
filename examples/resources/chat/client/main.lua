RegisterNetEvent('chat:message', function(msg)
    if type(msg) ~= 'table' then return end
    print(('chat: %s: %s'):format(tostring(msg.name), tostring(msg.text)))
end)

AddEventHandler('onClientResourceStart', function(name)
    print(('client resource %s started'):format(name))
end)

AddStateBagChangeHandler('role', nil, function(bag, key, value)
    print(('state %s.%s = %s'):format(bag, key, tostring(value)))
end)

CreateThread(function()
    Wait(1000)
    -- Shown locally right away and replicated to the server + every other client.
    LocalPlayer.state.ready = true
    print(('client thread ready: player %d, role %s, server %s, ready %s'):format(
        PlayerId(), tostring(LocalPlayer.state.role), tostring(GlobalState.serverName), tostring(LocalPlayer.state.ready)))
end)
