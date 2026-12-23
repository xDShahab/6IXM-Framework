(() => {
  'use strict';
  const actions = [];
  const callbacks = new Map();
  let nextId = 1;
  function enqueue(action) {
    if (actions.length >= 512) throw new Error('JavaScript resource action limit exceeded');
    actions.push(action);
  }
  function callback(fn) {
    if (typeof fn !== 'function') throw new TypeError('Expected function');
    if (callbacks.size >= 4096) throw new Error('JavaScript resource callback limit exceeded');
    const id = nextId++;
    callbacks.set(id, fn);
    return id;
  }
  globalThis.on = (name, fn) => enqueue({type:'listen',name:String(name),id:callback(fn),network:false});
  globalThis.onNet = (name, fn) => enqueue({type:'listen',name:String(name),id:callback(fn),network:true});
  globalThis.emit = (name, ...args) => enqueue({type:'emit',name:String(name),args,network:false});
  globalThis.emitNet = (name, ...args) => enqueue({type:'emit',name:String(name),args,network:true});
  globalThis.SendNUIMessage = data => enqueue({type:"nui_message",data});
  globalThis.RegisterNUICallback = (name, fn) => enqueue({type:"nui_listen",name:String(name),id:callback(fn)});
  function timer(fn, delay, interval) {
    const id = callback(fn);
    enqueue({type:'timer',id,interval,delay: Math.max(1, Math.min(Number(delay) || 0, 2147483647))});
    return id;
  }
  globalThis.setTimeout = (fn, delay=0) => timer(fn,delay,false);
  globalThis.setInterval = (fn, delay=0) => timer(fn,delay,true);
  globalThis.clearTimeout = globalThis.clearInterval = id => { callbacks.delete(id); enqueue({type:'cancel_timer',id}); };
  let resourceName = '', gameTime = 0, server = false;
  globalThis.GetCurrentResourceName = () => resourceName;
  globalThis.GetGameTimer = () => gameTime;
  globalThis.IsDuplicityVersion = () => server;
  globalThis.console = Object.freeze({log: (...args) => enqueue({type:'log',message:args.map(String).join(' ')}),error: (...args) => enqueue({type:'log',message:args.map(String).join(' ')})});
  Object.defineProperties(globalThis, {
    __sixmContext: {value(name, time, isServer) { resourceName = name; gameTime = time; server = isServer; }},
    __sixmInvoke: {value(id, source, args, once) {
      const fn = callbacks.get(id);
      if (once) callbacks.delete(id);
      if (fn) { globalThis.source = source; fn(...args); }
    }},
    __sixmNuiInvoke: {value(id, data) {
      const fn = callbacks.get(id);
      if (!fn) throw new Error("Unknown NUI callback");
      let response;
      fn(data, value => { response = value; });
      if (response === undefined) throw new Error("NUI callback did not provide a response");
      return JSON.stringify(response);
    }},
    __sixmDrain: {value() { return JSON.stringify(actions.splice(0)); }}
  });
})();
