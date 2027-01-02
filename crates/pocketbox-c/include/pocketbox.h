/*
 * A Linux to use from a program: start it, run commands in it, connect to its ports.
 *
 *     char *error = NULL;
 *     pocketbox_options *options = pocketbox_open("web.qcow2");
 *     pocketbox_set_temporary(options);
 *     pocketbox_publish(options, 80);
 *     pocketbox_machine *web = pocketbox_start(options, &error);
 *     pocketbox_options_free(options);
 *     if (!web) { puts(error); pocketbox_string_free(error); return 1; }
 *
 * Text is UTF-8 and ends with a zero byte; it is copied, so that it need not be kept. What a
 * function returns as a pointer is freed with the function for its type, which takes NULL too.
 *
 * Functions that can fail return NULL, false or -1 then. They have a last parameter for the reason,
 * to be freed with pocketbox_string_free; it is set only if they fail, and may be NULL. A mistake in
 * options or in a command, such as text that is not UTF-8, is told when they are used.
 *
 * Machines and processes can be used by several threads at the same time, options and commands by
 * one. Nothing may be used by anybody when it is freed, or later.
 *
 * The interface may still change: compare pocketbox_version() with POCKETBOX_VERSION.
 */
#ifndef POCKETBOX_H
#define POCKETBOX_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define POCKETBOX_VERSION "0.0.1"
#define POCKETBOX_ABI_VERSION 1

/* How a machine is to start. */
typedef struct pocketbox_options pocketbox_options;
/* A Linux that runs in this process, until it is stopped or freed. */
typedef struct pocketbox_machine pocketbox_machine;
/* A command to run. */
typedef struct pocketbox_command pocketbox_command;
/* A command that runs in a machine. */
typedef struct pocketbox_process pocketbox_process;

/* How a command ended, and what it said. Each text has a zero byte after its end. */
typedef struct pocketbox_output {
    /* Its exit status; 128 and the number of the signal, if one ended it. */
    int32_t code;
    char *out;
    size_t out_size;
    /* What it wrote to its output for errors. */
    char *err;
    size_t err_size;
} pocketbox_output;

/* The version of the library. Not to be freed. */
const char *pocketbox_version(void);
/* The ABI changes when existing bindings can no longer use this interface. */
uint32_t pocketbox_abi_version(void);
/* SHA-256 of the core build inputs, or "unmanaged" for a direct cargo build.
 * This string belongs to the library. */
const char *pocketbox_core_id(void);
/* The release of the Linux inside, at https://github.com/loykin/pocketbox/releases/tag/ and this.
 * That has its source and licences. This string belongs to the library. */
const char *pocketbox_guest(void);
void pocketbox_string_free(char *text);
/* Whether the Linux is inside the library. It is, unless the build was told to
 * leave it out. Then machines start only where the cache of this user has it. */
bool pocketbox_carries_linux(void);
/* Has `tell` called with the reason before the kernel is compiled for this computer, by the thread
 * that starts a machine then. That can take a minute, and is done once. A library with the Linux
 * inside does it only if the compiled kernel in there does not fit. `data` is passed on, and is used
 * until this is called again; NULL for `tell` ends it. That waits for a `tell` that runs, so neither
 * it nor its `data` is in use once this returns, and `tell` itself must not call this or start a
 * machine. The reason is freed after the call. */
void pocketbox_on_kernel_compile(void (*tell)(const char *why, void *data), void *data);

/* A machine with the box in this file, which `pocketbox new` or pocketbox_create made. What changes in it stays,
 * unless it is temporary. */
pocketbox_options *pocketbox_open(const char *file);
/* A machine with nothing but the Linux of pocketbox. Its files are in its memory. */
pocketbox_options *pocketbox_plain(void);
void pocketbox_options_free(pocketbox_options *options);

/* Forgets at the end what was changed in the box. Its file is only read, so that many machines can
 * start from it at the same time. */
void pocketbox_set_temporary(pocketbox_options *options);
/* Lets the box have the hosts and ports it asks for in its file, though the user of this computer
 * did not allow them. Whoever made the box may have asked for anything. */
void pocketbox_set_trust(pocketbox_options *options);
/* Memory in MiB, 48 to 2048, instead of what the box has, or of 1024. */
void pocketbox_set_memory(pocketbox_options *options, uint32_t mib);
/* Processors, instead of what the box has, or of 4. */
void pocketbox_set_cpus(pocketbox_options *options, uint32_t count);
/* Lets it connect to this host and those under it. */
void pocketbox_allow_host(pocketbox_options *options, const char *host);
/* Lets it connect to the whole internet. */
void pocketbox_allow_internet(pocketbox_options *options);
/* Leads a free port of this computer to `port` in the machine. pocketbox_port tells which. */
void pocketbox_publish(pocketbox_options *options, uint16_t port);
/* Leads the port `from` of this computer to `port` in the machine. */
void pocketbox_publish_at(pocketbox_options *options, uint16_t from, uint16_t port);
/* Shows a folder of this computer in the machine at `at`. */
void pocketbox_share(pocketbox_options *options, const char *folder, const char *at,
                     bool read_only);

/* Lets a paused box go on where it was, with the memory, processors, hosts and ports it had. The
 * folders it saw have to be there again. If it is temporary, it stays paused, and many machines can
 * go on from the same moment. */
void pocketbox_set_resume(pocketbox_options *options);
/* Starts the box also if it is paused, and forgets what it was doing. */
void pocketbox_set_anew(pocketbox_options *options);

/* Makes the box, whose file must not be there yet. It can get as large as `size` bytes, of which
 * its file has only what is used; 0 is 32 GiB. The memory, processors and hosts of the options are
 * kept in it, and the ports of pocketbox_publish_at. */
bool pocketbox_create(const pocketbox_options *options, uint64_t size, char **error);
/* Starts a machine, and returns when it can run commands. The options can be used again. */
pocketbox_machine *pocketbox_start(const pocketbox_options *options, char **error);
/* The port of this computer that leads to `port` in the machine, or -1. */
int32_t pocketbox_port(const pocketbox_machine *machine, uint16_t port, char **error);
/* Waits until a program in the machine listens on `port`, where others can reach it. */
bool pocketbox_wait_for_port(const pocketbox_machine *machine, uint16_t port, uint64_t timeout_ms,
                             char **error);
/* Keeps what is on the disk of its box now as a snapshot, while it goes on. */
bool pocketbox_snapshot(const pocketbox_machine *machine, const char *name, char **error);
/* As pocketbox_box_backup, of its box as it is now, while it goes on. */
char *pocketbox_backup(const pocketbox_machine *machine, const char *place, uint32_t keep,
                       char **error);
/* Keeps its box as it is now, with the memory and all that runs in it, in the file, and ends the
 * machine. pocketbox_set_resume lets it go on, also on another computer. If this fails, the machine
 * goes on. */
bool pocketbox_pause(const pocketbox_machine *machine, char **error);
/* The next command that ran in the box when it was paused, in the order they were started, or NULL
 * if there are no more. They go on without this, too. */
pocketbox_process *pocketbox_resumed(const pocketbox_machine *machine);
/* Stops it and all that runs in it, also for other threads that wait for that. Then the file of its
 * box is complete, and free. */
bool pocketbox_stop(const pocketbox_machine *machine, char **error);
/* Stops it too, if that was not done. */
void pocketbox_machine_free(pocketbox_machine *machine);

/* A command: the program and what it gets, and NULL after the last. It runs as the user `user` in
 * their home, and gets no input. */
pocketbox_command *pocketbox_command_new(const char *const *parts);
void pocketbox_command_free(pocketbox_command *command);
/* Who runs it, such as "root". */
void pocketbox_command_user(pocketbox_command *command, const char *name);
/* The folder it starts in. */
void pocketbox_command_folder(pocketbox_command *command, const char *path);
/* A variable of its environment. */
void pocketbox_command_env(pocketbox_command *command, const char *name, const char *value);
/* What it reads from its standard input. */
void pocketbox_command_input(pocketbox_command *command, const void *bytes, size_t size);
/* Lets one that pocketbox_spawn starts have more input while it runs, after that of
 * pocketbox_command_input. */
void pocketbox_command_open_input(pocketbox_command *command);
/* Has pocketbox_run kill it, and fail, if it takes longer than this. */
void pocketbox_command_timeout(pocketbox_command *command, uint64_t timeout_ms);

/* Runs a command until it ends. That its exit status is not 0 is no failure of this. */
pocketbox_output *pocketbox_run(const pocketbox_machine *machine, const pocketbox_command *command,
                                char **error);
void pocketbox_output_free(pocketbox_output *output);

/* Starts a command, and lets it run while the program goes on. */
pocketbox_process *pocketbox_spawn(const pocketbox_machine *machine,
                                   const pocketbox_command *command, char **error);
/* The program and what it got, as a list in JSON. */
char *pocketbox_process_command(const pocketbox_process *process);
/* Waits for output, puts up to `size` bytes of it to `to`, and returns how many. 0 is its end. What
 * nobody reads is kept until the process is freed. */
size_t pocketbox_process_read(const pocketbox_process *process, void *to, size_t size);
/* The same of its output for errors. */
size_t pocketbox_process_read_errors(const pocketbox_process *process, void *to, size_t size);
/* Gives it more to read from its standard input, if that is open. Waits while the command does not
 * take what is there already. That this returns does not mean that the command has read it. */
bool pocketbox_process_write(const pocketbox_process *process, const void *bytes, size_t size,
                             char **error);
/* Ends its input: the command reads the end of it after what was written. */
void pocketbox_process_close_input(const pocketbox_process *process);
/* Asks it to end (SIGTERM), and kills it if it does not within this time. */
void pocketbox_process_stop(const pocketbox_process *process, uint64_t grace_ms);
/* Ends it at once. */
void pocketbox_process_kill(const pocketbox_process *process);
/* Waits until it ends, and returns what was not read of its output. */
pocketbox_output *pocketbox_process_wait(const pocketbox_process *process, char **error);
/* The process goes on, until the machine stops. Its input ends. */
void pocketbox_process_free(pocketbox_process *process);

/* What there is to do with the files of boxes that do not run. Lists are in JSON, as the command
 * `pocketbox` has them with --json. */

/* What a box is doing: {"state": "stopped"}, or "running", "paused" or "busy". Those that run or are
 * paused have more. A box that a machine has is busy. */
char *pocketbox_box_state(const char *file, char **error);
/* Keeps what it is now under a name. */
bool pocketbox_box_snapshot(const char *file, const char *name, char **error);
/* The snapshots: [{"name": "one", "made": "2026-12-25T13:45:01Z"}], the oldest first. */
char *pocketbox_box_snapshots(const char *file, char **error);
bool pocketbox_box_delete_snapshot(const char *file, const char *name, char **error);
/* Makes it what it was, but for its settings. What it is now becomes the snapshot
 * "before-restore". */
bool pocketbox_box_restore(const char *file, const char *name, char **error);
/* Puts a copy under `place`, a folder or s3://BUCKET/PATH, into a folder with its name, and deletes
 * all but the last `keep` copies there, or none with 0. Returns where the copy is. */
char *pocketbox_box_backup(const char *file, const char *place, uint32_t keep, char **error);
/* The backups at a place: [{"backup": "…", "made": "…", "size": 1}], the oldest first. */
char *pocketbox_backups(const char *place, char **error);
/* Gets a backup, or the newest one if `from` is where those of a box are, to the file `to`, or to
 * the current folder if that is NULL. Returns where it is now. */
char *pocketbox_fetch(const char *from, const char *to, char **error);

#ifdef __cplusplus
}
#endif

#endif
