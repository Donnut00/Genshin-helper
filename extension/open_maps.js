// Pure decision logic for "open the web maps once per app session" (node-testable, no chrome.* here).
(function (root) {
  'use strict';

  function validSessionId(status) {
    const id = status && status.app_session_id;
    return typeof id === 'number' && Number.isFinite(id) && id > 0 ? id : null;
  }

  // Session id to remember after acting on this /status, or null when nothing must happen.
  function sessionToHandle(status, lastHandledId) {
    if (!status || status.open_maps_on_start !== true) return null;
    const id = validSessionId(status);
    if (id === null || id === lastHandledId) return null;
    return id;
  }

  // (status, lastHandledId, openTabUrls, registry) -> default URLs of providers with no open tab.
  function planOpenMaps(status, lastHandledId, openTabUrls, registry) {
    if (sessionToHandle(status, lastHandledId) === null) return [];
    const urls = Array.isArray(openTabUrls) ? openTabUrls : [];
    return ['hoyolab', 'appsample'].filter((id) => {
      const provider = registry.PROVIDERS[id];
      return !urls.some((u) => provider.matchesUrl(u));
    }).map((id) => registry.PROVIDERS[id].defaultUrl);
  }

  const api = { sessionToHandle, planOpenMaps };
  if (root && typeof root === 'object') root.GHOpenMaps = api;
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
})(typeof globalThis !== 'undefined' ? globalThis : (typeof self !== 'undefined' ? self : this));
