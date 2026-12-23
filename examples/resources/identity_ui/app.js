const form = document.querySelector('form');
const status = document.querySelector('#status');
form.addEventListener('submit', async event => {
  event.preventDefault();
  try {
    const response = await fetch('__nui/callback/profile', {method:'POST', headers:{'Content-Type':'application/json'},body:JSON.stringify({name:document.querySelector('#name').value})});
    const data = await response.json();
    status.textContent = data.ok ? 'Character saved.' : data.error;
  } catch { status.textContent = 'Client connection unavailable.'; }
});
async function poll() {
  try {
    const response = await fetch('__nui/messages', {cache:'no-store'});
    if (response.ok) for (const message of await response.json()) {
      if (message.action === 'profile') status.textContent = `Welcome, ${message.name}.`;
    }
  } finally { setTimeout(() => void poll().catch(() => {}), 500); }
}
void poll().catch(() => {});
