#pragma once
// Poll without reaping so the PID stays reserved through group cleanup.
int octoii_process_exited(int pid);
