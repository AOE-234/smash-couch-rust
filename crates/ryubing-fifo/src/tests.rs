// Synthetic command streams exercise the processor without a graphics device.

use crate::*;

#[derive(Default)]
struct RecordingBus {
    writes: Vec<(Engine, u32, u32)>,
    reads: Vec<(Engine, u32)>,
    read_value: u32,
    flushes: usize,
    draws: usize,
    reject: bool,
}

impl Bus for RecordingBus {
    fn read(&mut self, engine: Engine, offset: u32) -> Result<u32> {
        self.reads.push((engine, offset));
        Ok(self.read_value)
    }

    fn write(&mut self, engine: Engine, offset: u32, value: u32) -> Result<()> {
        if self.reject {
            return Err(Error::Bus("rejected write"));
        }

        self.writes.push((engine, offset, value));
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.flushes += 1;
        Ok(())
    }

    fn deferred_draws(&mut self) -> Result<()> {
        self.draws += 1;
        Ok(())
    }
}

fn header(operation: u32, sub: u32, method: u32, count: u32) -> u32 {
    (operation << 29) | ((count & 0x1fff) << 16) | ((sub & 7) << 13) | (method & 0xfff)
}

fn immediate(assignment: u32, destination: u32, source: u32, value: i32, exit: bool) -> u32 {
    1 | (assignment << 4)
        | (u32::from(exit) << 7)
        | (destination << 8)
        | (source << 11)
        | (((value as u32) & 0x3ffff) << 14)
}

fn branch(source: u32, displacement: i32, nonzero: bool, no_delay: bool) -> u32 {
    7 | (u32::from(nonzero) << 4)
        | (u32::from(no_delay) << 5)
        | (source << 11)
        | (((displacement as u32) & 0x3ffff) << 14)
}

fn upload(
    processor: &mut Processor,
    bus: &mut RecordingBus,
    slot: u32,
    position: u32,
    code: &[u32],
) -> Result<()> {
    processor.write(bus, Engine::Fifo, 0x45 * 4, position)?;

    for &word in code {
        processor.write(bus, Engine::Fifo, 0x46 * 4, word)?;
    }

    processor.write(bus, Engine::Fifo, 0x47 * 4, slot)?;
    processor.write(bus, Engine::Fifo, 0x48 * 4, position)?;

    Ok(())
}

#[test]
fn incrementing_packet_survives_batch_boundaries() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    processor.process(&mut bus, 0x1000, &[header(1, 1, 0x100, 3), 11])?;

    assert_eq!(processor.dma_state().remaining, 2);
    assert_eq!(processor.dma_state().method, 0x101);

    processor.process(&mut bus, 0x2000, &[22, 33])?;

    assert_eq!(
        bus.writes,
        vec![
            (Engine::Compute, 0x400, 11),
            (Engine::Compute, 0x404, 22),
            (Engine::Compute, 0x408, 33),
        ]
    );

    assert_eq!(processor.dma_state().remaining, 0);
    assert_eq!(bus.flushes, 2);

    Ok(())
}

#[test]
fn nonincrementing_and_one_increment() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    processor.process(
        &mut bus,
        0,
        &[
            header(3, 4, 0x100, 2),
            1,
            2,
            header(5, 3, 0x120, 3),
            3,
            4,
            5,
        ],
    )?;

    assert_eq!(
        bus.writes,
        vec![
            (Engine::Dma, 0x400, 1),
            (Engine::Dma, 0x400, 2),
            (Engine::TwoD, 0x480, 3),
            (Engine::TwoD, 0x484, 4),
            (Engine::TwoD, 0x484, 5),
        ]
    );

    Ok(())
}

#[test]
fn immediate_and_ignored_operations() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    processor.process(
        &mut bus,
        0,
        &[
            header(0, 0, 0x100, 1),
            header(2, 0, 0x100, 1),
            header(6, 0, 0x100, 1),
            header(7, 0, 0x100, 1),
            header(4, 7, 0x100, 123),
            header(4, 0, 0x100, 0x1fff),
        ],
    )?;

    assert_eq!(bus.writes, vec![(Engine::ThreeD, 0x400, 0x1fff)]);

    Ok(())
}

#[test]
fn fifo_methods_ignore_subchannel() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    processor.process(&mut bus, 0, &[header(4, 7, 0x14, 123)])?;

    assert_eq!(bus.writes, vec![(Engine::Fifo, 0x50, 123)]);

    Ok(())
}

#[test]
fn inline_data_can_span_batches() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    processor.process(&mut bus, 0, &[header(3, 2, 0x6d, 3), 10])?;
    processor.process(&mut bus, 8, &[20, 30])?;

    assert_eq!(
        bus.writes,
        vec![
            (Engine::InlineToMemory, 0x1b4, 10),
            (Engine::InlineToMemory, 0x1b4, 20),
            (Engine::InlineToMemory, 0x1b4, 30),
        ]
    );

    Ok(())
}

#[test]
fn uniform_buffer_fast_path_targets_three_d() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    processor.process(&mut bus, 0, &[header(3, 1, 0x8e4, 2), 10, 20])?;

    assert_eq!(
        bus.writes,
        vec![
            (Engine::ThreeD, 0x8e4 * 4, 10),
            (Engine::ThreeD, 0x8e4 * 4, 20),
        ]
    );

    Ok(())
}

#[test]
fn upload_and_call_using_submitted_words() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    let code = [
        immediate(2, 2, 0, 0x1100, false),
        immediate(4, 3, 1, 0, true),
        immediate(4, 4, 1, 1, false),
        0,
    ];

    let words = [
        header(4, 0, 0x45, 0),
        header(3, 0, 0x46, 4),
        code[0],
        code[1],
        code[2],
        code[3],
        header(4, 0, 0x47, 0),
        header(4, 0, 0x48, 0),
        header(4, 0, 0xe00, 41),
    ];

    processor.process(&mut bus, 0, &words)?;

    assert_eq!(
        bus.writes,
        vec![(Engine::ThreeD, 0x400, 41), (Engine::ThreeD, 0x404, 42),]
    );

    assert_eq!(bus.draws, 1);

    Ok(())
}

#[test]
fn macro_arguments_survive_split_packets() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    upload(
        &mut processor,
        &mut bus,
        0,
        0,
        &[
            immediate(6, 2, 0, 0x1100, false),
            immediate(3, 3, 1, 0, true),
            immediate(4, 4, 3, 0, false),
            0,
        ],
    )?;

    processor.process(&mut bus, 0x1000, &[header(5, 3, 0xe00, 3), 11, 22])?;

    assert!(bus.writes.is_empty());
    assert_eq!(processor.queued_arguments(), 1);

    processor.process(&mut bus, 0x2000, &[33])?;

    assert_eq!(
        bus.writes,
        vec![
            (Engine::TwoD, 0x400, 22),
            (Engine::TwoD, 0x404, 11),
            (Engine::TwoD, 0x408, 33),
        ]
    );

    assert_eq!(processor.queued_arguments(), 0);

    Ok(())
}

#[test]
fn taken_branch_executes_delay_and_suppresses_its_exit() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    upload(
        &mut processor,
        &mut bus,
        0,
        0,
        &[
            immediate(2, 2, 0, 0x1100, false),
            branch(0, 3, false, false),
            immediate(4, 3, 0, 10, true),
            immediate(4, 3, 0, 99, false),
            immediate(4, 3, 0, 20, true),
            immediate(4, 3, 0, 30, false),
            0,
        ],
    )?;

    processor.process(&mut bus, 0, &[header(4, 0, 0xe00, 0)])?;

    assert_eq!(
        bus.writes,
        vec![
            (Engine::ThreeD, 0x400, 10),
            (Engine::ThreeD, 0x404, 20),
            (Engine::ThreeD, 0x408, 30),
        ]
    );

    Ok(())
}

#[test]
fn taken_no_delay_branch_discards_prefetched_instruction() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    upload(
        &mut processor,
        &mut bus,
        0,
        0,
        &[
            immediate(2, 2, 0, 0x1100, false),
            branch(1, 3, true, true),
            immediate(4, 3, 0, 99, false),
            immediate(4, 3, 0, 98, false),
            immediate(4, 3, 0, 20, true),
            immediate(4, 3, 0, 30, false),
            0,
        ],
    )?;

    processor.process(&mut bus, 0, &[header(4, 0, 0xe00, 1)])?;

    assert_eq!(
        bus.writes,
        vec![(Engine::ThreeD, 0x400, 20), (Engine::ThreeD, 0x404, 30),]
    );

    Ok(())
}

#[test]
fn read_immediate_uses_byte_offsets() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus {
        read_value: 0xdead_beef,
        ..RecordingBus::default()
    };

    let read = 5 | (4 << 4) | (1 << 11) | (2 << 14) | 0x80;

    upload(
        &mut processor,
        &mut bus,
        0,
        0,
        &[
            immediate(2, 2, 0, 0x100, false),
            read,
            immediate(1, 0, 0, 0, false),
            0,
        ],
    )?;

    processor.process(&mut bus, 0, &[header(4, 0, 0xe00, 10)])?;

    assert_eq!(bus.reads, vec![(Engine::ThreeD, 48)]);
    assert_eq!(bus.writes, vec![(Engine::ThreeD, 0x400, 0xdead_beef)]);

    Ok(())
}

#[test]
fn missing_argument_is_an_error() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    upload(
        &mut processor,
        &mut bus,
        0,
        0,
        &[immediate(0, 2, 0, 0, true), 0, 0],
    )?;

    assert_eq!(
        processor.process(&mut bus, 0, &[header(4, 0, 0xe00, 1)]),
        Err(Error::ArgumentUnderflow)
    );

    Ok(())
}

#[test]
fn infinite_macro_is_bounded() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    upload(
        &mut processor,
        &mut bus,
        0,
        0,
        &[branch(0, 0, false, true), 0],
    )?;

    assert_eq!(
        processor.process(&mut bus, 0, &[header(4, 0, 0xe00, 0)]),
        Err(Error::InstructionLimit)
    );

    Ok(())
}

#[test]
fn negative_branch_target_is_rejected() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    upload(
        &mut processor,
        &mut bus,
        0,
        0,
        &[branch(0, -1, false, true), 0],
    )?;

    assert_eq!(
        processor.process(&mut bus, 0, &[header(4, 0, 0xe00, 0)]),
        Err(Error::InvalidProgramCounter(-1))
    );

    Ok(())
}

#[test]
fn invalid_instruction_is_rejected() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    upload(&mut processor, &mut bus, 0, 0, &[6, 0])?;

    assert_eq!(
        processor.process(&mut bus, 0, &[header(4, 0, 0xe00, 0)]),
        Err(Error::InvalidInstruction(6))
    );

    Ok(())
}

#[test]
fn invalid_uploads_and_exhausted_ram_are_rejected() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    assert_eq!(
        processor.write(&mut bus, Engine::Fifo, 0x45 * 4, 65536),
        Err(Error::InvalidCodePointer(65536))
    );

    assert_eq!(
        processor.write(&mut bus, Engine::Fifo, 0x47 * 4, 128),
        Err(Error::InvalidEntryPointer(128))
    );

    assert_eq!(
        processor.write(&mut bus, Engine::Fifo, 0x48 * 4, u32::MAX),
        Err(Error::InvalidEntryAddress(u32::MAX))
    );

    processor.write(&mut bus, Engine::Fifo, 0x45 * 4, 65535)?;
    processor.write(&mut bus, Engine::Fifo, 0x46 * 4, 0)?;

    assert_eq!(
        processor.write(&mut bus, Engine::Fifo, 0x46 * 4, 0),
        Err(Error::InvalidCodePointer(65536))
    );

    Ok(())
}

#[test]
fn argument_queue_has_global_limit() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    upload(
        &mut processor,
        &mut bus,
        0,
        0,
        &[immediate(1, 0, 0, 0, true), immediate(1, 0, 0, 0, false), 0],
    )?;

    processor.process(&mut bus, 0, &[header(4, 0, 0xe00, 0)])?;

    let arguments = vec![header(4, 0, 0xe01, 42); MAX_QUEUED_ARGUMENTS];

    processor.process(&mut bus, 0, &arguments)?;

    assert_eq!(processor.queued_arguments(), MAX_QUEUED_ARGUMENTS);

    assert_eq!(
        processor.process(&mut bus, 0, &[header(4, 0, 0xe01, 42)]),
        Err(Error::ArgumentOverflow)
    );

    processor.reset_stream();

    assert_eq!(processor.queued_arguments(), 0);

    Ok(())
}

#[test]
fn truncated_prefetch_is_rejected() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    upload(
        &mut processor,
        &mut bus,
        0,
        65535,
        &[immediate(1, 0, 0, 0, true)],
    )?;

    assert_eq!(
        processor.process(&mut bus, 0, &[header(4, 0, 0xe00, 0)]),
        Err(Error::InvalidProgramCounter(1))
    );

    Ok(())
}

#[test]
fn overflowing_gpu_address_is_rejected_before_writes() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    assert_eq!(
        processor.process(&mut bus, u64::MAX - 2, &[header(1, 0, 0x100, 1), 123],),
        Err(Error::AddressOverflow)
    );

    assert!(bus.writes.is_empty());

    Ok(())
}

#[test]
fn oversized_batch_is_rejected() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus::default();

    let words = vec![0; MAX_BATCH_WORDS + 1];

    assert_eq!(
        processor.process(&mut bus, 0, &words),
        Err(Error::BatchTooLarge)
    );

    Ok(())
}

#[test]
fn bus_errors_propagate() -> Result<()> {
    let mut processor = Processor::new()?;
    let mut bus = RecordingBus {
        reject: true,
        ..RecordingBus::default()
    };

    assert_eq!(
        processor.process(&mut bus, 0, &[header(4, 0, 0x100, 123)]),
        Err(Error::Bus("rejected write"))
    );

    Ok(())
}
