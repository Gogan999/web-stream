// The menu button over the stream on a touch screen (js/menu.js): its functions are one tap further
// in, in its list.
export async function openMenu(client) {
  await client.tap('#menu-button');
  await client.waitForSelector('#menu', { state: 'visible', timeout: 3000 });
}

// Opens the list, then taps an entry.
export async function fromMenu(client, entry) {
  await openMenu(client);
  await client.tap(entry);
}

// Settings and Files, from the list and by their own button.
export const openSettings = (client) => fromMenu(client, '#touch-settings');
export const openFiles = (client) => fromMenu(client, '#files-toggle');
export const closePanel = (client, panel = 'more') => client.tap(`#${panel}-close`);

// Closes the list.
export const closeWithMenu = (client) => client.tap('#menu-button');

// Opens Files as something dropped on the page does, with the toolbar and its button out of sight. The
// host has to take files for that.
export async function dropFiles(host, client) {
  await host.evaluate(() => window.__control.send(JSON.stringify({ type: 'uploads', enabled: true, maxSize: 1 << 20 })));
  await client.waitForSelector('#to-host:not([hidden])', { state: 'attached' });
  await client.evaluate(() => {
    document.getElementById('stage').dispatchEvent(Object.assign(new Event('drop', { bubbles: true, cancelable: true }), { dataTransfer: { types: ['Files'], files: [] } }));
  });
  await client.waitForSelector('#files', { state: 'visible', timeout: 3000 });
}
