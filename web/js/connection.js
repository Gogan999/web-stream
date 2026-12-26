// What the stage says while there is no live picture: the state in plain words and the one next
// step. Kept apart from the page so every state's wording is testable without a browser.

// Failures where asking the host again tells an unreachable PC from one that forgot this device.
export const UNSURE = new Set(['unreachable', 'signaling', 'lost']);

// The phase a session's status event puts the page in.
export function phaseOf({ state, code }) {
  if (state === 'failed' || state === 'connected') return state;
  return code === 'reconnecting' || code === 'interrupted' ? code : 'connecting';
}

const CHECK_PC = 'Check that the PC is on and that this device is on the same network or tunnel';

// Why a session ended, by the code on its status event: what happened, then what to do.
const FAILURES = {
  'bye:replaced': () => ['Another browser took over', 'The PC streams to one browser at a time. Connect again to take it back.'],
  'bye:host_shutdown': () => ['web-stream on the PC shut down', 'Start it again on the PC, then connect again.'],
  'bye:revoked': () => ['This browser was unpaired', 'Connect again to pair it with a new code.'],
  bye: () => ['The PC ended the session', 'Connect again.'],
  unreachable: (name) => [`Couldn't open the connection to ${name}`,
    'The PC answers and knows this device. Connect again; if it keeps failing, restart web-stream on the PC.'],
  signaling: () => ['Lost contact with the PC',
    'The PC answers. Connect again; if it keeps happening, restart web-stream on the PC.'],
  lost: () => ['The connection to the PC failed',
    'The PC answers, but the stream did not get through. Connect again; if it keeps failing, check that the network allows the stream.'],
  'host-error': () => ['The PC reported an error', 'Connect again. If it repeats, restart web-stream on the PC.'],
  error: () => ["The stream couldn't start", 'Connect again. If it repeats, reload this page.'],
};
FAILURES['bye:hostShutdown'] = FAILURES['bye:host_shutdown'];

// The stage's message, or null while the picture is live. `act` is what the button does; `announce`
// is what a screen reader hears ('' says nothing, undefined leaves the last announcement standing).
// `name` is the PC, `remote` one saved from another, `several` whether there is more than one.
// `pad`: used as a trackpad only, without a picture to wait for.
export function stageView({ phase, code = null, raw = '' }, { picture = false, pad = false, name, remote = false, several = false }) {
  const view = (title, detail, action, act, extra = {}) => ({
    title, detail, action, act, raw: '', announce: detail ? `${title}. ${detail}` : title, ...extra,
  });
  switch (phase) {
    case 'connecting':
      return view(`Connecting to ${name}…`, '', 'Cancel', 'disconnect');
    case 'interrupted':
      return view('Connection interrupted. Waiting for it to return…', '', 'Disconnect', 'disconnect');
    case 'reconnecting':
      return view('Connection lost. Trying again…', '', 'Disconnect', 'disconnect');
    case 'connected':
      return picture || pad ? null : view('Connected. Waiting for the picture…', '', 'Disconnect', 'disconnect', { announce: undefined });
    case 'checking':
      return view('Checking the PC…', '', 'Cancel', 'disconnect', { announce: '' });
    case 'unreachable':
      return view(`Can't reach ${name}`,
        `${CHECK_PC}.${remote ? " This device also has to trust the PC's certificate." : ''}`, 'Try again', 'retry');
    case 'unpaired':
      return view(`This browser isn't paired with ${name}`, 'Pair it with a code from the PC.', 'Pair this browser', 'pair');
    case 'failed': {
      if (code === 'pad-unsupported') return view("This PC can't be used as a trackpad yet", 'Update web-stream on that PC.', 'Show screen instead', 'screen');
      const reason = code?.startsWith('bye:') && !FAILURES[code] ? 'bye' : code;
      const [title, detail] = (FAILURES[reason] ?? FAILURES.error)(name);
      // The PC's own words are the news, so they are read out too.
      const extra = code === 'host-error' ? { raw, announce: `${title}. ${raw}. ${detail}` } : { raw };
      return view(title, detail, 'Connect again', 'connect', extra);
    }
    default:
      return view('Not connected', '', several ? `Connect to ${name}` : 'Connect', 'connect');
  }
}
