/*
 * ltpscan.c: LTP chunk sweep runner for the Rux kernel (runs as PID 1).
 *
 * Reads /test/linux-ltp/chunk.txt (one test name per line), runs each
 * /test/linux-ltp/testcases/bin/<name> with a wall-clock timeout
 * (SIGTERM at 30s, SIGKILL at 40s), captures the last 220 bytes of the
 * child's combined output, and prints one parseable line per test to
 * /dev/console:
 *
 *     RES|<name>|<rc>|<output-tail-flattened>
 *
 * rc is the waitpid status: WEXITSTATUS for normal exit, 128+sig for
 * signal death (so 158 = SIGKILL from the wall-clock kill = TIMEOUT).
 * A test that declares an iteration runtime longer than LONG_RUNTIME_S
 * runs with "-I <RUN_FOR_S>", inside the wall clock.
 * Sentinels SCAN_BEGIN / SCAN_DONE bracket the sweep; PID 1 parks in a
 * sleep loop afterwards so the kernel never sees init exit.
 *
 * Build: x86_64-linux-gnu-gcc -static -O2 -o ltpscan scripts/test/ltpscan/ltpscan.c
 * Install into the scan image as /test/ltpscan (mode 0755) with debugfs,
 * while no scan is running on the image.
 */
#include <errno.h>
#include <fcntl.h>
#include <elf.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define LTP_BIN "/test/linux-ltp/testcases/bin"
#define CHUNK_FILE "/test/linux-ltp/chunk.txt"
#define OUT_FILE "/tmp/ltpscan.out"
#define TERM_AFTER_MS 30000
#define KILL_AFTER_MS 40000
#define TAIL_BYTES 220
#define HELP_LIMIT_MS 5000
/* A test that declares a runtime of more than LONG_RUNTIME_S seconds for one
 * iteration loops until that time is over, so the wall clock ended it before
 * its verdict every time; such a test runs for RUN_FOR_S seconds instead,
 * by its own -I option. A test that runs over every file system (writev03:
 * four of them here) repeats the runtime per file system, which is what
 * bounds RUN_FOR_S. */
#define LONG_RUNTIME_S 20
#define RUN_FOR_S "4"
#define CAP_LINE "Test iteration runtime cap "

static void flush_tail(int fd, const char *name, int rc)
{
    char buf[TAIL_BYTES + 1];
    char flat[TAIL_BYTES * 2 + 1];
    off_t sz = lseek(fd, 0, SEEK_END);
    ssize_t want = TAIL_BYTES;
    ssize_t got = 0;
    size_t o = 0;

    if (sz > 0) {
        if ((off_t)want > sz)
            want = (ssize_t)sz;
        if (lseek(fd, sz - want, SEEK_SET) < 0)
            want = 0;
        if (want > 0)
            got = read(fd, buf, want);
    }
    for (ssize_t i = 0; i < got; i++) {
        char c = buf[i];
        /* Flatten control chars so the RES line stays on one console line */
        if (c == '\n' || c == '\r' || c == '\t')
            flat[o++] = ' ';
        else if ((unsigned char)c >= 0x20 || c == '\0')
            flat[o++] = c;
        if (o >= sizeof(flat) - 1)
            break;
    }
    /* Drop trailing spaces from stripped newlines */
    while (o > 0 && flat[o - 1] == ' ')
        o--;
    flat[o] = '\0';
    printf("RES|%s|%d|%s\n", name, rc, flat);
    fflush(stdout);
}

static int is_elf(const char *path)
{
    char magic[SELFMAG];
    int fd = open(path, O_RDONLY);
    int ok = 0;

    if (fd >= 0) {
        ok = read(fd, magic, sizeof(magic)) == (ssize_t)sizeof(magic)
            && memcmp(magic, ELFMAG, SELFMAG) == 0;
        close(fd);
    }
    return ok;
}

/*
 * The runtime a test declares for one iteration, in seconds; 0 when it
 * declares none or is not an ELF program. The library prints "Test
 * iteration runtime cap" in the help, which it handles while parsing the
 * options, before any setup of the test runs.
 */
static int declared_runtime(const char *binpath, const char *name)
{
    pid_t pid;
    int outfd, devnull, rfd;
    struct timespec ts = { 0, 10 * 1000 * 1000 };
    uint64_t elapsed_ms = 0;
    int runtime = 0;

    if (!is_elf(binpath))
        return 0;

    outfd = open(OUT_FILE, O_CREAT | O_TRUNC | O_RDWR, 0644);
    if (outfd < 0)
        return 0;
    devnull = open("/dev/null", O_RDONLY);

    pid = fork();
    if (pid < 0) {
        close(outfd);
        if (devnull >= 0)
            close(devnull);
        return 0;
    }
    if (pid == 0) {
        dup2(devnull >= 0 ? devnull : outfd, 0);
        dup2(outfd, 1);
        dup2(outfd, 2);
        execl(binpath, name, "-h", (char *)NULL);
        _exit(127);
    }
    if (devnull >= 0)
        close(devnull);
    close(outfd);

    for (;;) {
        pid_t r = waitpid(pid, NULL, WNOHANG);
        if (r == pid)
            break;
        if (r < 0 && errno != EINTR)
            break;
        nanosleep(&ts, NULL);
        elapsed_ms += 10;
        if (elapsed_ms >= HELP_LIMIT_MS) {
            kill(pid, SIGKILL);
            while (waitpid(pid, NULL, 0) < 0 && errno == EINTR)
                ;
            break;
        }
    }

    rfd = open(OUT_FILE, O_RDONLY);
    if (rfd >= 0) {
        /* A window of the last 64 bytes and one read: the line may straddle
         * two reads. */
        char win[64 + 512 + 1];
        size_t have = 0;
        for (;;) {
            ssize_t got = read(rfd, win + have, 512);
            const char *p;

            if (got <= 0)
                break;
            have += (size_t)got;
            win[have] = '\0';
            p = strstr(win, CAP_LINE);
            if (p) {
                int h, m, s;

                if (sscanf(p + strlen(CAP_LINE), "%dh %dm %ds", &h, &m, &s) == 3)
                    runtime = h * 3600 + m * 60 + s;
                break;
            }
            if (have > 64) {
                memmove(win, win + have - 64, 64);
                have = 64;
            }
        }
        close(rfd);
    }
    return runtime;
}

static int run_one(const char *name)
{
    char binpath[512];
    pid_t pid;
    int outfd, devnull;
    struct timespec ts = { 0, 200 * 1000 * 1000 };
    int status = 0;
    uint64_t elapsed_ms = 0;

    snprintf(binpath, sizeof(binpath), "%s/%s", LTP_BIN, name);
    int long_runtime = declared_runtime(binpath, name) > LONG_RUNTIME_S;

    outfd = open(OUT_FILE, O_CREAT | O_TRUNC | O_RDWR, 0644);
    if (outfd < 0) {
        printf("RES|%s|252|open-out-failed\n", name);
        fflush(stdout);
        return -1;
    }
    devnull = open("/dev/null", O_RDONLY);

    pid = fork();
    if (pid < 0) {
        printf("RES|%s|253|fork-failed\n", name);
        fflush(stdout);
        close(outfd);
        if (devnull >= 0)
            close(devnull);
        return -1;
    }
    if (pid == 0) {
        /* child */
        dup2(devnull >= 0 ? devnull : outfd, 0);
        dup2(outfd, 1);
        dup2(outfd, 2);
        if (long_runtime)
            execl(binpath, name, "-I", RUN_FOR_S, (char *)NULL);
        else
            execl(binpath, name, (char *)NULL);
        /* exec failed: report via the output file */
        dprintf(1, "exec-failed: %s: %s\n", binpath, strerror(errno));
        _exit(127);
    }
    if (devnull >= 0)
        close(devnull);

    for (;;) {
        pid_t r = waitpid(pid, &status, WNOHANG);
        if (r == pid)
            break;
        if (r < 0 && errno != EINTR) {
            status = 254;
            break;
        }
        nanosleep(&ts, NULL);
        elapsed_ms += 200;
        if (elapsed_ms == TERM_AFTER_MS)
            kill(pid, SIGTERM);
        else if (elapsed_ms >= KILL_AFTER_MS) {
            kill(pid, SIGKILL);
            /* Reap next iteration; loop again until waitpid succeeds */
            for (;;) {
                r = waitpid(pid, &status, WNOHANG);
                if (r == pid)
                    goto reaped;
                if (r < 0 && errno != EINTR) {
                    status = 254;
                    goto reaped;
                }
                nanosleep(&ts, NULL);
            }
        }
    }
reaped:
    close(outfd); /* child is gone; its dup is closed too */
    {
        int rfd = open(OUT_FILE, O_RDONLY);
        int rc;
        if (WIFSIGNALED(status))
            rc = 128 + WTERMSIG(status);
        else if (WIFEXITED(status))
            rc = WEXITSTATUS(status);
        else
            rc = 255;
        if (rfd >= 0) {
            flush_tail(rfd, name, rc);
            close(rfd);
        } else {
            printf("RES|%s|%d|\n", name, rc);
            fflush(stdout);
        }
    }
    return 0;
}

int main(void)
{
    int cons = open("/dev/console", O_WRONLY);
    if (cons >= 0) {
        dup2(cons, 1);
        dup2(cons, 2);
        if (cons > 2)
            close(cons);
    }
    setvbuf(stdout, NULL, _IONBF, 0);

    setenv("PATH", "/bin:/sbin:" LTP_BIN, 1);
    setenv("TMPDIR", "/tmp", 1);
    setenv("LTP_IPC_PATH", "/tmp/ltp-ipc", 1);
    setenv("HOME", "/", 1);
    /* runltp/ltp-pan start each test with CWD = the LTP bin dir: the new
     * API's resource-copy search path ($LTP_DATAROOT, $LTPROOT/testcases/
     * bin, then the STARTING cwd) only finds *_child binaries from there
     * (execve02/05, execveat01/02, creat07... otherwise TBROK "Failed to
     * copy resource"). */
    setenv("LTPROOT", "/test/linux-ltp", 1);

    chdir(LTP_BIN);

    FILE *f = fopen(CHUNK_FILE, "r");
    if (!f) {
        printf("SCAN_BEGIN\nchunk-open-failed: %s\nSCAN_DONE\n", CHUNK_FILE);
        fflush(stdout);
    } else {
        char line[256];
        printf("SCAN_BEGIN\n");
        fflush(stdout);
        while (fgets(line, sizeof(line), f)) {
            size_t n = strlen(line);
            while (n > 0 && (line[n - 1] == '\n' || line[n - 1] == '\r'))
                line[--n] = '\0';
            if (n == 0 || line[0] == '#')
                continue;
            run_one(line);
        }
        fclose(f);
        printf("SCAN_DONE\n");
        fflush(stdout);
    }

    /* PID 1 parks forever: init exit would take the kernel down */
    for (;;)
        sleep(3600);
    return 0;
}
