(function () {
  "use strict";

  if (typeof window === "undefined" || !window.location) {
    return;
  }

  if (!window.location.pathname.startsWith("/seerr-proxy")) {
    return;
  }

  var PROXY_PREFIX = "/seerr-proxy";

  var EXACT_OR_SUBPATH_ROUTES = [
    "/discover",
    "/movies",
    "/tv",
    "/movie",
    "/requests",
    "/issues",
    "/users",
    "/settings",
    "/profile",
    "/search",
    "/login"
  ];

  var PREFIX_PATHS = [
    "/api/v1/",
    "/_next/",
    "/imageproxy/",
    "/avatarproxy/",
    "/images/",
    "/os_icon",
    "/logo_",
    "/movie/"
  ];

  function shouldSkipPath(path) {
    return (
      path === PROXY_PREFIX ||
      path.startsWith(PROXY_PREFIX + "/") ||
      path.startsWith(PROXY_PREFIX + "?") ||
      path.startsWith(PROXY_PREFIX + "#") ||
      path === "/api/hub" ||
      path.startsWith("/api/hub/") ||
      path === "/seerr-bridge.js"
    );
  }

  function matchesRouteBoundary(path, route) {
    return (
      path === route ||
      path.startsWith(route + "/") ||
      path.startsWith(route + "?") ||
      path.startsWith(route + "#")
    );
  }

  function isSeerrRelativePath(path) {
    if (path === "/" || path.startsWith("/?") || path.startsWith("/#")) {
      return true;
    }
    for (var i = 0; i < PREFIX_PATHS.length; i++) {
      if (path.startsWith(PREFIX_PATHS[i])) {
        return true;
      }
    }
    for (var j = 0; j < EXACT_OR_SUBPATH_ROUTES.length; j++) {
      if (matchesRouteBoundary(path, EXACT_OR_SUBPATH_ROUTES[j])) {
        return true;
      }
    }
    return false;
  }

  function rewriteUrl(raw) {
    try {
      if (raw == null) {
        return raw;
      }

      var str;
      if (typeof raw === "string") {
        str = raw;
      } else if (typeof URL !== "undefined" && raw instanceof URL) {
        str = raw.toString();
      } else {
        return raw;
      }

      if (!str || str.startsWith("//")) {
        return raw;
      }

      // If same-origin full URL, normalize to root-relative path check first
      var origin = window.location.origin;
      if (origin && str.startsWith(origin + "/")) {
        var rel = str.slice(origin.length);
        if (shouldSkipPath(rel) || !isSeerrRelativePath(rel)) {
          return raw;
        }
        return origin + PROXY_PREFIX + rel;
      }

      // Ignore any other scheme/external URL (http:, https:, data:, blob:, ws:, wss:, etc.)
      if (!str.startsWith("/")) {
        return raw;
      }

      if (shouldSkipPath(str)) {
        return raw;
      }

      if (isSeerrRelativePath(str)) {
        return PROXY_PREFIX + str;
      }

      return raw;
    } catch (_err) {
      return raw;
    }
  }

  try {
    if (typeof window.fetch === "function") {
      var origFetch = window.fetch.bind(window);
      window.fetch = function (input, init) {
        try {
          if (typeof input === "string") {
            input = rewriteUrl(input);
          } else if (typeof URL !== "undefined" && input instanceof URL) {
            input = rewriteUrl(input.toString());
          } else if (typeof Request !== "undefined" && input instanceof Request) {
            var rewritten = rewriteUrl(input.url);
            if (typeof rewritten === "string" && rewritten !== input.url) {
              input = new Request(rewritten, input);
            }
          }
        } catch (_err) {
          // Fall through with original input
        }
        return origFetch(input, init);
      };
    }
  } catch (_err) {
    // Ignore read-only fetch
  }

  try {
    if (typeof XMLHttpRequest !== "undefined" && XMLHttpRequest.prototype && XMLHttpRequest.prototype.open) {
      var origOpen = XMLHttpRequest.prototype.open;
      XMLHttpRequest.prototype.open = function (method, url) {
        var args = Array.prototype.slice.call(arguments);
        try {
          if (typeof url === "string" || (typeof URL !== "undefined" && url instanceof URL)) {
            args[1] = rewriteUrl(url);
          }
        } catch (_err) {
          // Keep original URL
        }
        return origOpen.apply(this, args);
      };
    }
  } catch (_err) {
    // Ignore XHR patch failure
  }

  try {
    if (window.history && typeof window.history.pushState === "function") {
      var origPushState = window.history.pushState.bind(window.history);
      window.history.pushState = function (state, unused, url) {
        try {
          if (url !== undefined && url !== null) {
            url = rewriteUrl(url);
          }
        } catch (_err) {
          // Keep original URL
        }
        return origPushState(state, unused, url);
      };
    }

    if (window.history && typeof window.history.replaceState === "function") {
      var origReplaceState = window.history.replaceState.bind(window.history);
      window.history.replaceState = function (state, unused, url) {
        try {
          if (url !== undefined && url !== null) {
            url = rewriteUrl(url);
          }
        } catch (_err) {
          // Keep original URL
        }
        return origReplaceState(state, unused, url);
      };
    }
  } catch (_err) {
    // Ignore history patch failure
  }
})();
