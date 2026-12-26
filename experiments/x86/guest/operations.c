/* Nanoseconds for small operations */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#define NOINLINE __attribute__((noinline))
#define BARRIER __asm__ volatile("" ::: "memory")

static volatile long sink;
static char to[4096], from[4096];
static long numbers[512];
static void *volatile pointer;

static double now(void)
{
	struct timespec t;
	clock_gettime(CLOCK_MONOTONIC, &t);
	return t.tv_sec * 1e9 + t.tv_nsec;
}

NOINLINE static long leaf(long a) { __asm__ volatile(""); return a + 1; }
NOINLINE static long two(long a) { return leaf(a) + leaf(a + 1); }
NOINLINE static long four(long a) { return two(a) + two(a + 3); }
NOINLINE static long eight(long a) { return four(a) ^ four(a + 1); }
NOINLINE static long pushes(long a)
{
	__asm__ volatile("" ::: "rbx", "rbp", "r12", "r13", "r14", "r15");
	return a;
}

#define TIME(name, n, ...)                                              \
	{                                                               \
		double a = now();                                       \
		for (long i = 0; i < (n); i++) {                        \
			__VA_ARGS__;                                    \
		}                                                       \
		printf("%-10s %7.2f ns\n", name, (now() - a) / (n));    \
	}

int main(void)
{
	volatile long *v = numbers;
	long s = 0, p = 0;

	for (int i = 0; i < 512; i++)
		numbers[i] = (i * 77 + 1) & 511;
	TIME("empty", 50000000, __asm__ volatile(""))
	TIME("load", 50000000, s += v[i & 511])
	TIME("chase", 30000000, p = v[p])
	TIME("store", 50000000, v[88] = 1)
	TIME("call", 30000000, s += leaf(i))
	TIME("calltree", 3000000, s += eight(i))
	TIME("push6", 20000000, s += pushes(i))
	TIME("memset300", 3000000, memset(to, i, 300); BARRIER)
	TIME("memcpy20", 10000000, memcpy(to, from, 20 + (i & 1)); BARRIER)
	TIME("malloc", 3000000, pointer = malloc(40); free(pointer))
	sink = s + p;
	return 0;
}
