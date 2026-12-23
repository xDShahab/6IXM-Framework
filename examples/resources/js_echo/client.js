onNet('js_echo:reply', (message) => {
  console.log('Server replied:', message.text);
});
on('onClientResourceStart', (resourceName) => {
  if (resourceName === 'js_echo') setTimeout(() => emitNet('js_echo:request', 'Hello 6IXM'), 1500);
});
