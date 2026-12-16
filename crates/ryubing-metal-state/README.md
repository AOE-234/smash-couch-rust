# Metal texture and buffer rules

This code calculates how to lay out a depth or stencil transfer, when a snapshot can be reused, how to expand indices, and which parts of a buffer are still in use. It does not submit commands to a GPU.

The direct sources are the `DepthSnapshot*` policies, `DepthStencilTransferLayout`, `DepthStencilAttachmentState`, `IndexBufferPattern`, `BitMap` and `BufferUsageBitmap` in Ryubing's Metal backend, along with `TextureCreateInfo`, `Target` and `ResourceLayout` in the graphics abstraction layer. See the [reference build](https://github.com/AOE-234/metal-backend/tree/82c6fe94d66311b266107af5e06738f68d634396/smash-couch/releases/59.0.0) for the exact sources. The original copyright and MIT terms are in the [project license](../../LICENSE).

The Rust port checks byte ranges, size arithmetic and storage allocation before using guest-supplied values. See the [software checks and remaining hardware tests](../../docs/CHECKS.md).
