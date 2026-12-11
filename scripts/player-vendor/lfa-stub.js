// Stub replacing `lfa-ponyfill` when bundling `jassub-worker.js`.
// McHub enforces `connect-src 'self'` and passes `queryFonts: false`, so remote
// Google Fonts fetching is disabled and never requested.
export async function queryRemoteFonts() {
  return [];
}
