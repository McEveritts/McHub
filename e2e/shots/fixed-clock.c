/*
 * Loaded into the demo server, so that pictures show the same times whenever they are taken. The
 * server's calendar starts at MCHUB_FIXED_CLOCK (seconds since 1970) and runs a thousand times
 * slower than the real one. Timers use another clock and are not affected.
 */
#define _GNU_SOURCE
#include <stdlib.h>
#include <sys/time.h>
#include <time.h>

#ifdef __APPLE__
#define REPLACE(mine, theirs)                                             \
  __attribute__((used, section("__DATA,__interpose"))) static struct {    \
    const void *new_one, *old_one;                                        \
  } replace_##theirs = {mine, theirs};
#define real_clock_gettime clock_gettime
#else
#include <sys/syscall.h>
#include <unistd.h>
static int real_clock_gettime(clockid_t id, struct timespec *t) {
  return syscall(SYS_clock_gettime, id, t);
}
#endif

static const long long SECOND = 1000000000LL;
static long long calendar_start, timer_start;

static long long timer_now(void) {
  struct timespec t;
  real_clock_gettime(CLOCK_MONOTONIC, &t);
  return t.tv_sec * SECOND + t.tv_nsec;
}

__attribute__((constructor)) static void start(void) {
  const char *at = getenv("MCHUB_FIXED_CLOCK");
  calendar_start = (at ? atoll(at) : 0) * SECOND;
  timer_start = timer_now();
}

static long long calendar_now(void) {
  return calendar_start + (timer_now() - timer_start) / 1000;
}

int fixed_clock_gettime(clockid_t id, struct timespec *t) {
#ifdef CLOCK_REALTIME_COARSE
  if (id == CLOCK_REALTIME_COARSE) id = CLOCK_REALTIME;
#endif
  if (id != CLOCK_REALTIME) return real_clock_gettime(id, t);
  long long now = calendar_now();
  t->tv_sec = now / SECOND;
  t->tv_nsec = now % SECOND;
  return 0;
}

int fixed_gettimeofday(struct timeval *t, void *zone) {
  (void)zone;
  long long now = calendar_now();
  t->tv_sec = now / SECOND;
  t->tv_usec = now % SECOND / 1000;
  return 0;
}

time_t fixed_time(time_t *out) {
  time_t now = calendar_now() / SECOND;
  if (out) *out = now;
  return now;
}

#ifdef __APPLE__
REPLACE(fixed_clock_gettime, clock_gettime)
REPLACE(fixed_gettimeofday, gettimeofday)
REPLACE(fixed_time, time)
#else
int clock_gettime(clockid_t id, struct timespec *t) { return fixed_clock_gettime(id, t); }
int gettimeofday(struct timeval *t, void *zone) { return fixed_gettimeofday(t, zone); }
time_t time(time_t *out) { return fixed_time(out); }
#endif
