#define _POSIX_C_SOURCE 200809L
#include <sys/wait.h>
#include <errno.h>
#include "process.h"

int octoii_process_exited(int pid) {
    siginfo_t info = {0};
    int rc;
    do {
        rc = waitid(P_PID, (id_t)pid, &info, WEXITED | WNOHANG | WNOWAIT);
    } while (rc < 0 && errno == EINTR);
    return rc < 0 ? -1 : info.si_pid == pid;
}
