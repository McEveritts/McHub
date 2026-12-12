// Minimal MIT-licensed requestVideoFrameCallback fallback shim used in place of
// GPL-3.0 `rvfc-polyfill` when bundling `jassub`. Modern browsers expose the native API.
if (
  typeof HTMLVideoElement !== "undefined" &&
  !("requestVideoFrameCallback" in HTMLVideoElement.prototype)
) {
  const handles = new Map();
  let nextId = 1;

  HTMLVideoElement.prototype.requestVideoFrameCallback = function (callback) {
    const id = nextId++;
    const video = this;
    const rafId = requestAnimationFrame((now) => {
      handles.delete(id);
      callback(now, {
        presentationTime: now,
        expectedDisplayTime: now,
        width: video.videoWidth,
        height: video.videoHeight,
        mediaTime: video.currentTime,
        presentedFrames: 0,
        processingDuration: 0,
      });
    });
    handles.set(id, rafId);
    return id;
  };

  HTMLVideoElement.prototype.cancelVideoFrameCallback = function (id) {
    const rafId = handles.get(id);
    if (rafId !== undefined) {
      handles.delete(id);
      cancelAnimationFrame(rafId);
    }
  };
}
