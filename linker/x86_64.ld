/* Programs with std: userspace's layout (a static executable at 4 MiB, one
   PT_LOAD segment per permission set), plus thread-local storage. The ELF
   header and program headers are mapped with the code, where std finds the
   TLS segment (`__ehdr_start`). */

OUTPUT_FORMAT(elf64-x86-64)
ENTRY(_start)

PHDRS
{
    text   PT_LOAD FILEHDR PHDRS FLAGS((1 << 0) | (1 << 2)); /* R X */
    rodata PT_LOAD FLAGS((1 << 2));                          /* R   */
    data   PT_LOAD FLAGS((1 << 1) | (1 << 2));               /* R W */
    tls    PT_TLS FLAGS((1 << 2));
}

SECTIONS
{
    . = 0x400000 + SIZEOF_HEADERS;

    .text : { *(.text .text.*) } :text

    . = ALIGN(CONSTANT(MAXPAGESIZE));
    .rodata : { *(.rodata .rodata.*) } :rodata
    .got : { *(.got .got.*) } :rodata

    . = ALIGN(CONSTANT(MAXPAGESIZE));
    .data : { *(.data .data.*) } :data
    /* The TLS segment's initial values (the template each thread copies)
       and its zeroed part, which takes no space here. */
    .tdata : { *(.tdata .tdata.*) } :data :tls
    .tbss : { *(.tbss .tbss.*) *(.tcommon) } :data :tls
    .bss : { *(.bss .bss.*) *(COMMON) } :data

    /DISCARD/ : { *(.eh_frame*) *(.note .note.*) *(.comment) }
}
