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

// Closes the list, or Settings in fullscreen.
export const closeWithMenu = (client) => client.tap('#menu-button');
