/* Instructions the processor refuses have to become signals of the program that ran them. */
#include <setjmp.h>
#include <signal.h>
#include <stdio.h>

static sigjmp_buf back;
static volatile int got;
static char bytes[64] __attribute__((aligned(16)));

static void handler(int sig)
{
	got = sig;
	siglongjmp(back, 1);
}

/* Runs CODE with p aligned and not, 500 times each, and counts wrong answers. */
#define TRY(name, code, ...)                                      \
	do {                                                      \
		int wrong = 0;                                    \
		for (int i = 0; i < 1000; i++) {                  \
			char *p = bytes + (i & 1);                \
			got = 0;                                  \
			if (!sigsetjmp(back, 1))                  \
				__asm__ volatile(code ::"r"(p) : __VA_ARGS__); \
			if (got != (i & 1 ? SIGSEGV : 0))         \
				wrong++;                          \
		}                                                 \
		printf(name ": %d wrong\n", wrong);               \
	} while (0)

int main(void)
{
	signal(SIGSEGV, handler);
	signal(SIGBUS, handler);
	signal(SIGFPE, handler);
	TRY("movaps", "movaps %%xmm0, (%0)", "memory");
	TRY("paddd", "paddd (%0), %%xmm1", "xmm1");
	got = 0;
	if (!sigsetjmp(back, 1))
		__asm__ volatile("xorl %%edx, %%edx; movl $1, %%eax; xorl %%ecx, %%ecx; divl %%ecx"
				 ::: "rax", "rcx", "rdx");
	printf("div: signal %d\n", got);
	return 0;
}
