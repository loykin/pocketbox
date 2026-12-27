/* What a C program does with the library. scripts/test-c.sh builds and runs it. */

#include "pocketbox.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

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

int main(void) {
    CHECK(!strcmp(pocketbox_version(), POCKETBOX_VERSION));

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
    puts("the C interface works");
    return 0;
}
