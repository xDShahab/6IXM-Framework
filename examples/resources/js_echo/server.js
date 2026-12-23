onNet('js_echo:request', (text) => {
  const player = Number(source);
  if (!Number.isInteger(player) || player <= 0 || typeof text !== 'string' || text.length > 100) return;
  emitNet('js_echo:reply', player, { text, player });
});
console.log('JavaScript echo resource started');
