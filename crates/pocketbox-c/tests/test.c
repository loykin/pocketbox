/* What a C program does with the library. scripts/test-c.sh builds and runs it. */

#include "pocketbox.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#include <windows.h>
#endif

static char *error;

#define CHECK(what)                                                                                \
    do {                                                                                           \
        if (!(what)) {                                                                             \
            printf("line %d: %s: %s\n", __LINE__, #what, error ? error : "no error");              \
            exit(1);                                                                               \
        }                                                                                          \
    } while (0)

/* The last call failed with this in its reason. */
static void failed(const char *part, int line) {
    if (!error || !strstr(error, part)) {
        printf("line %d: not \"%s\": %s\n", line, part, error ? error : "no error");
        exit(1);
    }
    pocketbox_string_free(error);
    error = NULL;
}

static pocketbox_command *command(const char *script) {
    const char *parts[] = {"sh", "-c", script, NULL};
    return pocketbox_command_new(parts);
}

/* The text says what the box is or has. */
static void has(char *text, const char *part, int line) {
    if (!text || !strstr(text, part)) {
        printf("line %d: not \"%s\": %s\n", line, part, text ? text : error);
        exit(1);
    }
    pocketbox_string_free(text);
}

/* A box from the first file to a copy, in this folder. */
static void boxes(const char *folder) {
    char file[1000], copy[1000];
    snprintf(file, sizeof file, "%s/c.qcow2", folder);
    snprintf(copy, sizeof copy, "%s/copy.qcow2", folder);
    pocketbox_options *options = pocketbox_open(file);
    pocketbox_set_memory(options, 256);
    CHECK(pocketbox_create(options, 0, &error));
    CHECK(!pocketbox_create(options, 0, &error));
    failed("c.qcow2", __LINE__);
    has(pocketbox_box_state(file, &error), "{\"state\":\"stopped\"}", __LINE__);
    pocketbox_machine *machine = pocketbox_start(options, &error);
    CHECK(machine);
    CHECK(!pocketbox_resumed(machine));
    has(pocketbox_box_state(file, &error), "busy", __LINE__);
    CHECK(pocketbox_snapshot(machine, "first", &error));
    pocketbox_command *late = command("echo up; until [ -e /tmp/go ]; do sleep 0.1; done; echo down; exit 9");
    pocketbox_process *process = pocketbox_spawn(machine, late, &error);
    CHECK(process);
    char piece[8];
    CHECK(pocketbox_process_read(process, piece, sizeof piece) == 3);
    char *backup = pocketbox_backup(machine, folder, 2, &error);
    CHECK(backup);
    CHECK(pocketbox_pause(machine, &error));
    CHECK(!pocketbox_process_wait(process, &error));
    failed("paused", __LINE__);
    pocketbox_process_free(process);
    pocketbox_command_free(late);
    pocketbox_machine_free(machine);

    has(pocketbox_box_state(file, &error), "paused", __LINE__);
    CHECK(!pocketbox_start(options, &error));
    failed("is paused", __LINE__);
    pocketbox_set_resume(options);
    machine = pocketbox_start(options, &error);
    CHECK(machine);
    process = pocketbox_resumed(machine);
    CHECK(process && !pocketbox_resumed(machine));
    has(pocketbox_process_command(process), "[\"sh\",\"-c\",\"echo up;", __LINE__);
    /* Not before, however long the backup took. */
    pocketbox_command *go = command("touch /tmp/go");
    pocketbox_output_free(pocketbox_run(machine, go, &error));
    CHECK(!error);
    pocketbox_command_free(go);
    pocketbox_output *output = pocketbox_process_wait(process, &error);
    CHECK(output && output->code == 9 && !strcmp(output->out, "down\n"));
    pocketbox_output_free(output);
    pocketbox_process_free(process);
    CHECK(pocketbox_stop(machine, &error));
    pocketbox_machine_free(machine);
    pocketbox_options_free(options);

    CHECK(pocketbox_box_snapshot(file, "second", &error));
    CHECK(pocketbox_box_restore(file, "first", &error));
    CHECK(pocketbox_box_delete_snapshot(file, "first", &error));
    CHECK(!pocketbox_box_delete_snapshot(file, "first", &error));
    failed("no snapshot", __LINE__);
    has(pocketbox_box_snapshots(file, &error), "\"name\":\"second\"}", __LINE__);
    has(pocketbox_box_backup(file, folder, 0, &error), "c", __LINE__);
    char place[1000];
    snprintf(place, sizeof place, "%s/c", folder);
    has(pocketbox_backups(place, &error), "\"made\":\"20", __LINE__);
    has(pocketbox_fetch(backup, copy, &error), "copy.qcow2", __LINE__);
    pocketbox_string_free(backup);
    has(pocketbox_box_state(copy, &error), "stopped", __LINE__);
    CHECK(!pocketbox_box_state(NULL, &error));
    failed("the file of the box is NULL", __LINE__);
}

static void compiles(const char *why, void *data) {
    printf("the kernel is compiled: %s\n", why);
    ++*(int *)data;
}

/* The argument is an empty folder for boxes. */
#ifdef _WIN32
int wmain(int count, wchar_t **arguments) {
    CHECK(count == 2);
    /* The narrow arguments would be in the local code page. Leave room for /copy.qcow2. */
    char folder[1000 - sizeof "/copy.qcow2" + 1];
    CHECK(WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, arguments[1], -1, folder,
                              sizeof folder, NULL, NULL));
#else
int main(int count, char **arguments) {
    CHECK(count == 2);
    const char *folder = arguments[1];
#endif
    CHECK(!strcmp(pocketbox_version(), POCKETBOX_VERSION));
    CHECK(pocketbox_abi_version() == POCKETBOX_ABI_VERSION);
    CHECK(strlen(pocketbox_core_id()) == 64);
    CHECK(strncmp(pocketbox_guest(), "guest-", 6) == 0);

    int compiled = 0;
    pocketbox_on_kernel_compile(compiles, &compiled);

    /* Mistakes are told, and never end the program. */
    CHECK(!pocketbox_start(NULL, &error));
    failed("the options is NULL", __LINE__);
    CHECK(!pocketbox_start(NULL, NULL));
    pocketbox_options *options = pocketbox_open("no-such-box.qcow2");
    CHECK(!pocketbox_start(options, &error));
    failed("no-such-box.qcow2", __LINE__);
    pocketbox_options_free(options);
    options = pocketbox_plain();
    pocketbox_allow_host(options, "\xff");
    pocketbox_set_memory(options, 256);
    CHECK(!pocketbox_start(options, &error));
    failed("a host is not UTF-8", __LINE__);
    pocketbox_options_free(options);
    pocketbox_options_free(NULL);
    pocketbox_machine_free(NULL);
    pocketbox_command_free(NULL);
    pocketbox_process_free(NULL);
    pocketbox_output_free(NULL);
    pocketbox_string_free(NULL);

    options = pocketbox_plain();
    pocketbox_set_memory(options, 256);
    pocketbox_set_cpus(options, 2);
    pocketbox_publish(options, 8080);
    pocketbox_machine *machine = pocketbox_start(options, &error);
    CHECK(machine);
    pocketbox_machine *second = pocketbox_start(options, &error);
    CHECK(second);
    pocketbox_options_free(options);
    /* With the Linux inside, it is there as soon as it starts. */
    CHECK(!pocketbox_carries_linux() || !compiled);
    pocketbox_on_kernel_compile(NULL, NULL);
    CHECK(pocketbox_port(machine, 8080, &error) > 0);
    CHECK(pocketbox_port(machine, 8080, &error) != pocketbox_port(second, 8080, &error));
    CHECK(pocketbox_port(machine, 80, &error) == -1);
    failed("port 80", __LINE__);
    pocketbox_machine_free(second);

    /* All that a command has, and bytes that are no text. */
    pocketbox_command *all = command("id -un; pwd; echo \"$A\"; cat; echo bad >&2; exit 3");
    pocketbox_command_user(all, "root");
    pocketbox_command_folder(all, "/tmp");
    pocketbox_command_env(all, "A", "\xea\xb0\x80 b");
    pocketbox_command_input(all, "x\0y", 3);
    for (int i = 0; i < 2; i++) {
        pocketbox_output *output = pocketbox_run(machine, all, &error);
        CHECK(output);
        CHECK(output->code == 3);
        const char said[] = "root\n/tmp\n\xea\xb0\x80 b\nx\0y";
        CHECK(output->out_size == sizeof said - 1);
        CHECK(!memcmp(output->out, said, sizeof said));
        CHECK(!strcmp(output->err, "bad\n") && output->err_size == 4);
        pocketbox_output_free(output);
    }
    pocketbox_command_free(all);

    pocketbox_command *slow = command("sleep 50");
    pocketbox_command_timeout(slow, 200);
    CHECK(!pocketbox_run(machine, slow, &error));
    failed("did not end", __LINE__);
    pocketbox_command_free(slow);
    pocketbox_command *none = pocketbox_command_new(NULL);
    CHECK(!pocketbox_run(machine, none, &error));
    failed("the command is NULL", __LINE__);
    pocketbox_command_free(none);

    /* One that runs on, and is a server. */
    CHECK(!pocketbox_wait_for_port(machine, 8080, 100, &error));
    failed("nothing listens on port 8080", __LINE__);
    pocketbox_command *serve = command("echo up; echo no >&2; nc -lk -p 8080 -e cat");
    pocketbox_process *server = pocketbox_spawn(machine, serve, &error);
    CHECK(server);
    pocketbox_command_free(serve);
    char piece[3] = {0};
    CHECK(pocketbox_process_read(server, piece, 1) == 1 && piece[0] == 'u');
    CHECK(pocketbox_process_read(server, piece, sizeof piece) == 2);
    CHECK(!memcmp(piece, "p\n", 2));
    CHECK(pocketbox_process_read_errors(server, piece, 2) == 2 && piece[0] == 'n');
    CHECK(pocketbox_wait_for_port(machine, 8080, 10000, &error));
    pocketbox_process_stop(server, 5000);
    pocketbox_output *end = pocketbox_process_wait(server, &error);
    CHECK(end && end->code == 128 + 15);
    CHECK(pocketbox_process_read(server, piece, 1) == 0);
    pocketbox_output_free(end);
    pocketbox_process_free(server);

    /* One that gets its input while it runs. */
    pocketbox_command *talk = command("while read a; do echo \"got $a\"; done; exit 4");
    pocketbox_command_open_input(talk);
    pocketbox_process *talks = pocketbox_spawn(machine, talk, &error);
    CHECK(talks);
    pocketbox_command_free(talk);
    char answer[9] = {0};
    for (int i = 0; i < 2; i++) {
        CHECK(pocketbox_process_write(talks, "one\n", 4, &error));
        for (size_t size = 0; size < 8;) {
            size_t more = pocketbox_process_read(talks, answer + size, 8 - size);
            CHECK(more);
            size += more;
        }
        CHECK(!strcmp(answer, "got one\n"));
    }
    CHECK(!pocketbox_process_write(talks, NULL, 1, &error));
    failed("the input is NULL", __LINE__);
    pocketbox_process_close_input(talks);
    CHECK(!pocketbox_process_write(talks, "two\n", 4, &error));
    failed("not open", __LINE__);
    end = pocketbox_process_wait(talks, &error);
    CHECK(end && end->code == 4 && !end->out_size);
    pocketbox_output_free(end);
    pocketbox_process_free(talks);

    /* It is there after the machine, and freed later. */
    pocketbox_command *sleeps = command("sleep 50");
    pocketbox_process *left = pocketbox_spawn(machine, sleeps, &error);
    CHECK(left);
    CHECK(pocketbox_stop(machine, &error));
    CHECK(pocketbox_stop(machine, &error));
    CHECK(!pocketbox_process_wait(left, &error));
    failed("", __LINE__);
    CHECK(!pocketbox_spawn(machine, sleeps, &error));
    failed("the machine was stopped", __LINE__);
    pocketbox_command_free(sleeps);
    pocketbox_machine_free(machine);
    pocketbox_process_free(left);
    boxes(folder);
    puts("the C interface works");
    return 0;
}
