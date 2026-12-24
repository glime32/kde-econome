// Le temps passe FOIS plus vite pour le programme chargé avec : horloge monotone multipliée, attentes divisées.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <poll.h>
#include <time.h>

int clock_gettime(clockid_t c, struct timespec *t) {
    static int (*vrai)(clockid_t, struct timespec *);
    static struct timespec debut;
    if (!vrai) {
        vrai = dlsym(RTLD_NEXT, "clock_gettime");
        vrai(CLOCK_MONOTONIC, &debut);
    }
    int r = vrai(c, t);
    if (r || c != CLOCK_MONOTONIC)
        return r;
    long long ns = ((t->tv_sec - debut.tv_sec) * 1000000000LL + t->tv_nsec - debut.tv_nsec) * FOIS + debut.tv_nsec;
    t->tv_sec = debut.tv_sec + ns / 1000000000;
    t->tv_nsec = ns % 1000000000;
    return 0;
}

int poll(struct pollfd *f, nfds_t n, int ms) {
    static int (*vrai)(struct pollfd *, nfds_t, int);
    if (!vrai)
        vrai = dlsym(RTLD_NEXT, "poll");
    return vrai(f, n, ms > 0 ? (ms + FOIS - 1) / FOIS : ms);
}
