// Writes down which functions of a program run, in the order in which they're called for the first time. Each one gets a breakpoint at its start, which goes away once the program gets there. So
// this hardly takes longer than usual. Only for Linux on ARM64, see `remake.py`:
//
//   FUNCTIONS=<file with their addresses in hex> CALLED=<file for those that ran> LD_PRELOAD=called.so <program>
#define _GNU_SOURCE
#include <link.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <ucontext.h>

static const unsigned BREAKPOINT = 0xd4200000;
static unsigned long base, start, end;
static unsigned *instructions, *called;
static atomic_int count;

static void reached(int signal, siginfo_t *info, void *context) {
  unsigned long at = ((ucontext_t *)context)->uc_mcontext.pc;
  if (at < start || at >= end) abort();
  unsigned instruction = instructions[(at - start) / 4];
  // Another thread can have been faster.
  if (atomic_exchange((_Atomic unsigned *)at, instruction) == BREAKPOINT) called[atomic_fetch_add(&count, 1)] = at - base;
  __builtin___clear_cache((char *)at, (char *)at + 4);
}

static int find_code(struct dl_phdr_info *program, size_t size, void *data) {
  base = program->dlpi_addr;
  for (int i = 0; i < program->dlpi_phnum; i++) {
    const ElfW(Phdr) *part = &program->dlpi_phdr[i];
    if (part->p_type == PT_LOAD && part->p_flags & PF_X) start = (base + part->p_vaddr) & -4096ul, end = (base + part->p_vaddr + part->p_memsz + 4095) & -4096ul;
  }
  // The program itself comes before its libraries.
  return 1;
}

__attribute__((constructor)) static void begin(void) {
  dl_iterate_phdr(find_code, NULL);
  struct sigaction action = {.sa_sigaction = reached, .sa_flags = SA_SIGINFO | SA_ONSTACK};
  sigaction(SIGTRAP, &action, NULL);
  instructions = malloc(end - start), called = malloc(end - start);
  memcpy(instructions, (void *)start, end - start);
  mprotect((void *)start, end - start, PROT_READ | PROT_WRITE | PROT_EXEC);
  FILE *functions = fopen(getenv("FUNCTIONS"), "r");
  for (unsigned long at; fscanf(functions, "%lx", &at) == 1;) *(unsigned *)(base + at) = BREAKPOINT;
  fclose(functions);
  __builtin___clear_cache((char *)start, (char *)end);
}

__attribute__((destructor)) static void finish(void) {
  FILE *file = fopen(getenv("CALLED"), "w");
  // Other threads may still run, and then the last one isn't written yet.
  for (int i = 0; i < count; i++) if (called[i]) fprintf(file, "%x\n", called[i]);
  fclose(file);
}
