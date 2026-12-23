MEMORY
{
    FLASH : ORIGIN = 0x08000000, LENGTH = 2048K
    /* AXI SRAM. The ethernet DMA can not access the DTCM at 0x20000000. */
    RAM   : ORIGIN = 0x24000000, LENGTH = 512K
}
