// Classic BPF over little-endian struct seccomp_data on the two Pod ABIs.
pub const X86: u32 = 0xc000003e;
pub const ARM: u32 = 0xc00000b7;
pub fn program(arch: u32, investigation: bool) -> Vec<(u16, u8, u8, u32)> {
	let (set, pr) = match arch {
		X86 => (160, 302),
		ARM => (164, 261),
		_ => panic!("unsupported ABI"),
	};
	// Resource is an unsigned int in the kernel. Ignore high garbage bits.
	// new_limit is a pointer and both words must be zero for a read.
	let mut filter = vec![
		(32, 0, 0, 4),
		(21, 1, 0, arch),
		(6, 0, 0, 0x80000000),
		(32, 0, 0, 0),
	];
	if investigation {
		// No inherited network descriptors. Deny socket creation, socket
		// transmission and asynchronous I/O for every test descendant.
		let calls = match arch {
			X86 => [41, 42, 44, 46, 307, 425, 426, 427],
			ARM => [198, 203, 206, 211, 269, 425, 426, 427],
			_ => unreachable!(),
		};
		for syscall in calls {
			filter.extend([(21, 0, 1, syscall), (6, 0, 0, 0x50001)]);
		}
	}
	filter.extend([
		(69, 10, 0, 0x40000000), // reject x32
		(21, 0, 2, set),
		(32, 0, 0, 16),
		(21, 7, 8, 6),
		(21, 0, 7, pr),
		(32, 0, 0, 24),
		(21, 0, 5, 6),
		(32, 0, 0, 32),
		(21, 0, 2, 0),
		(32, 0, 0, 36),
		(21, 1, 0, 0),
		(6, 0, 0, 0x50001),
		(6, 0, 0, 0x7fff0000),
	]);
	filter
}
pub fn clamp(ceiling: u64, hard: u64) -> u64 {
	ceiling.min(hard)
}
pub fn blocked(docker: bool, investigation: bool) -> u32 {
	(1 << 24)
		| if investigation {
			(1 << 6) | (1 << 7)
		} else {
			0
		} | if docker {
		0
	} else {
		(1 << 12) | (1 << 13) | (1 << 18) | (1 << 21)
	}
}
#[test]
fn profiles() {
	assert_eq!(clamp(800, 100), 100);
	assert_eq!(clamp(800, u64::MAX), 800);
	for cap in 0..32 {
		for docker in [true, false] {
			for investigation in [true, false] {
				assert_eq!(
					blocked(docker, investigation) & (1 << cap) != 0,
					cap == 24
						|| investigation && [6, 7].contains(&cap)
						|| !docker && [12, 13, 18, 21].contains(&cap)
				)
			}
		}
	}
}
#[test]
fn syscall_policy() {
	for (abi, set, pr) in [(X86, 160, 302), (ARM, 164, 261)] {
		let eval = |investigation: bool, audit, nr, a, b, c: u64| {
			let data = [nr, audit, 0, 0, a, 0, b, 0, c as u32, (c >> 32) as u32];
			let mut acc = 0;
			let mut skip = 0;
			for (op, t, f, k) in program(abi, investigation) {
				if skip > 0 {
					skip -= 1;
					continue;
				}
				match op {
					32 => acc = data[k as usize / 4],
					21 => skip = if acc == k { t } else { f },
					69 => skip = if acc & k != 0 { t } else { f },
					6 => return k,
					_ => unreachable!(),
				}
			}
			panic!()
		};
		assert_eq!(eval(false, 0, set, 6, 0, 0), 0x80000000);
		assert_eq!(eval(true, 0, set, 6, 0, 0), 0x80000000);
		assert_eq!(eval(true, abi, set, 6, 0, 0), 0x50001);
		assert_eq!(eval(true, abi, pr, 0, 6, 0), 0x7fff0000);
		assert_eq!(eval(true, abi, 0x40000000 | 41, 0, 0, 0), 0x50001);
		let socket = if abi == X86 { 41 } else { 198 };
		for nr in [socket, 425, 426, 427] {
			assert_eq!(eval(false, abi, nr, 0, 0, 0), 0x7fff0000);
			assert_eq!(eval(true, abi, nr, 0, 0, 0), 0x50001);
		}
		assert_eq!(eval(false, abi, set, 6, 0, 0), 0x50001);
		assert_eq!(eval(false, abi, set, 7, 0, 0), 0x7fff0000);
		for ptr in [1, 1 << 32] {
			assert_eq!(eval(false, abi, pr, 0, 6, ptr), 0x50001);
			assert_eq!(eval(false, abi, pr, 0, 7, ptr), 0x7fff0000)
		}
		assert_eq!(eval(false, abi, pr, 0, 6, 0), 0x7fff0000)
	}
}
