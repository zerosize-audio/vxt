// SPDX-License-Identifier: GPL-3.0-only
// C ABI over esp::Dispatcher. The dump function is the reference harness's dumpState
// (esp_ref.cpp in the scratch differential harness), so its text can be compared with the
// Rust interpreter's dump byte for byte.
#include "esp_native.h"

#include "esp/esp.h"

#include <algorithm>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <memory>
#include <string>
#include <vector>

namespace esp
{
	// Chip-state image, layout version 1 (esp-dsp/src/image.rs, the normative layout). Friend of
	// Base and Interpreter, so it reads and writes the protected and private state directly.
	// Little-endian, byte by byte, no padding.
	template <int N>
	struct StateImage
	{
		using RuntimeT = Runtime<N>;
		using Eram = EramRuntime<N>;
		using Core = CoreRuntime;

		static constexpr uint32_t kVersion = 1;
		static constexpr size_t kHeader = 8;	// version, lg2_eram
		// Bytes up to and including the DINT edge count: every field of the layout before the edge
		// list. The ERAM arrays take 6 bytes per entry (i32 memory, u16 packed).
		static constexpr size_t kFixed = 14679 + 6 * size_t(Eram::size);
		static constexpr uint32_t kMaxEdges = 8;

		struct Writer
		{
			std::vector<uint8_t>& out;
			void u8(uint8_t v) { out.push_back(v); }
			void flag(bool v) { out.push_back(v ? 1 : 0); }
			void u16(uint16_t v)
			{
				u8(uint8_t(v));
				u8(uint8_t(v >> 8));
			}
			void u32(uint32_t v)
			{
				u16(uint16_t(v));
				u16(uint16_t(v >> 16));
			}
			void i32(int32_t v) { u32(uint32_t(v)); }
			void u64(uint64_t v)
			{
				u32(uint32_t(v));
				u32(uint32_t(v >> 32));
			}
		};

		// Bounds-checked: a read past the end yields zero and clears ok. The length is checked
		// before any read, so ok is only cleared by a layout mismatch or an out-of-range index.
		struct Reader
		{
			const uint8_t* p;
			const uint8_t* end;
			bool ok = true;
			uint8_t u8()
			{
				if (p == end)
				{
					ok = false;
					return 0;
				}
				return *p++;
			}
			bool flag() { return u8() != 0; }
			uint16_t u16()
			{
				const uint16_t lo = u8();
				const uint16_t hi = u8();
				return uint16_t(lo | (hi << 8));
			}
			uint32_t u32()
			{
				const uint32_t lo = u16();
				const uint32_t hi = u16();
				return lo | (hi << 16);
			}
			int32_t i32() { return int32_t(u32()); }
			uint64_t u64()
			{
				const uint64_t lo = u32();
				const uint64_t hi = u32();
				return lo | (hi << 32);
			}
		};

		static void writeAccumulator(Writer& w, const Accumulator& a)
		{
			w.i32(a.acc);
			for (int32_t h : a.hist) w.i32(h);
			w.u32(uint32_t(a.head));
			w.flag(a.outputClear);
		}

		static void writeCore(Writer& w, const Core& c)
		{
			for (int32_t v : c.iram) w.i32(v);
			w.u32(c.iramPos);
			writeAccumulator(w, c.accA);
			writeAccumulator(w, c.accB);
			w.u32(c.pc);
			w.i32(c.pcjumpat);
			w.i32(c.pcjumpto);
			w.i32(c.lastMulInputA);
			w.u8(c.lastCoefficientTransform);
			w.flag(c.lastMul30);
			w.u16(c.skipfieldPos);
			w.u16(c.skipfieldNeg);
			w.u8(c.predicateReady);
			w.u8(c.predicateValues);
			w.flag(c.comparePending);
			w.flag(c.compareNegative);
			w.u8(c.dintPin);
			w.flag(c.irq1Sign);
		}

		static void readAccumulator(Reader& r, Accumulator& a)
		{
			a.acc = r.i32();
			for (int32_t& h : a.hist) h = r.i32();
			a.head = r.i32();
			if (a.head < 0 || a.head >= Accumulator::delay) r.ok = false;
			a.outputClear = r.flag();
		}

		static void readCore(Reader& r, Core& c)
		{
			for (int32_t& v : c.iram) v = r.i32();
			c.iramPos = r.u32();
			if (c.iramPos > IRAM_MASK) r.ok = false;
			readAccumulator(r, c.accA);
			readAccumulator(r, c.accB);
			c.pc = r.u32();
			if (c.pc >= PRAM_WORDS) r.ok = false;
			c.pcjumpat = r.i32();
			c.pcjumpto = r.i32();
			c.lastMulInputA = r.i32();
			c.lastCoefficientTransform = r.u8();
			c.lastMul30 = r.flag();
			c.skipfieldPos = r.u16();
			c.skipfieldNeg = r.u16();
			c.predicateReady = r.u8();
			c.predicateValues = r.u8();
			c.comparePending = r.flag();
			c.compareNegative = r.flag();
			c.dintPin = r.u8();
			c.irq1Sign = r.flag();
		}

		// False when the chip holds more than eight DINT edges (the image cannot carry them).
		static bool write(const Interpreter<N>& ip, std::vector<uint8_t>& out)
		{
			const unsigned edges = ip.dintEdgeCount();
			if (edges > kMaxEdges) return false;
			out.clear();
			out.reserve(kFixed + 5 * size_t(edges));
			Writer w{out};
			const RuntimeT& rt = ip.runtime();
			const Eram& eram = rt.eram;

			w.u32(kVersion);
			w.u32(uint32_t(N));
			for (const Core& c : rt.core) writeCore(w, c);
			for (int32_t v : rt.gram) w.i32(v);
			for (int32_t v : rt.mulcoeffs) w.i32(v);
			for (uint8_t b : rt.mailbox) w.u8(b);

			for (unsigned i = 0; i < Eram::size; ++i) w.i32(eram.memory[i]);
			for (unsigned i = 0; i < Eram::size; ++i) w.u16(eram.packed[i]);
			w.i32(eram.readLatch);
			w.i32(eram.writeLatch);
			w.i32(eram.varOffset);
			w.u16(eram.readPacked);
			w.u16(eram.readPackedNext);
			w.u16(eram.writePackedNext);
			w.u32(eram.pos);
			w.u32(eram.effectiveAddr);
			w.u32(eram.immOffsetAccNext);
			w.u32(eram.highOffset);
			w.u32(eram.varOffsetNext);
			w.i32(eram.writeLatchNext);
			w.u64(eram.cycle);
			w.u64(eram.cycleCommit);
			w.u64(eram.cycleStartNext);
			w.u64(eram.cycleStartCurrent);
			w.u64(eram.nextCommandCycle);
			w.u8(eram.modeCurrent);
			w.u8(eram.modeNext);
			w.flag(eram.activeCurrent);
			w.flag(eram.activeNext);
			w.flag(eram.shortCurrent);
			w.flag(eram.shortNext);
			w.u32(eram.lowEffectiveAddr);
			w.i32(eram.readRawNext);
			w.u8(eram.deferredCommand);
			w.u8(eram.memoryMode);
			w.flag(eram.compress);
			w.flag(eram.staticBus);

			w.flag(rt.irq1History);
			w.flag(rt.irq1Request);
			w.u8(rt.publishedDint);
			w.u32(rt.frameCycle);
			w.flag(rt.framePaused);

			for (const auto& core : ip.words)
				for (uint32_t v : core) w.u32(v);
			for (uint8_t b : ip.configuration) w.u8(b);
			w.u8(ip.ifMode);
			for (uint8_t b : ip.staging) w.u8(b);
			for (int32_t t : ip.hostTailAddress) w.i32(t);
			w.flag(ip.externalClockPresent);
			w.u8(ip.iramInhibit);
			w.flag(ip.conditionalBranches);
			w.flag(ip.irq0SelectCore1);
			w.flag(ip.irq1SelectCore1);
			w.u32(ip.dintFrameCycles);
			w.flag(ip.m_inhibitFastPath);
			w.u64(ip.inhibitedFrames());
			w.u32(edges);
			for (unsigned i = 0; i < edges; ++i)
			{
				const DintEdge& e = ip.dintEdge(i);
				w.u16(e.cycle);
				w.u8(e.before);
				w.u8(e.after);
			}
			return true;
		}

		// Returns 0 on success; on a nonzero code the header or the length was rejected before any
		// state was written (see esp_native_import_image for the codes).
		static int read(Interpreter<N>& ip, const uint8_t* data, size_t n)
		{
			if (n < kHeader) return 3;
			Reader r{data, data + n};
			if (r.u32() != kVersion) return 1;
			if (r.u32() != uint32_t(N)) return 2;
			if (n < kFixed) return 4;
			// The edge count is the last field before the edge list.
			Reader count{data + kFixed - 4, data + n};
			const uint32_t edges = count.u32();
			if (edges > kMaxEdges || n != kFixed + 5 * size_t(edges)) return 4;

			// Runtime (the coefficient and shift tables are derived and rebuilt below).
			RuntimeT& rt = ip.runtime();
			Eram& eram = rt.eram;
			for (Core& c : rt.core) readCore(r, c);
			for (int32_t& v : rt.gram) v = r.i32();
			for (int32_t& v : rt.mulcoeffs) v = r.i32();
			for (uint8_t& b : rt.mailbox) b = r.u8();

			for (unsigned i = 0; i < Eram::size; ++i) eram.memory[i] = r.i32();
			for (unsigned i = 0; i < Eram::size; ++i) eram.packed[i] = r.u16();
			eram.readLatch = r.i32();
			eram.writeLatch = r.i32();
			eram.varOffset = r.i32();
			eram.readPacked = r.u16();
			eram.readPackedNext = r.u16();
			eram.writePackedNext = r.u16();
			eram.pos = r.u32();
			eram.effectiveAddr = r.u32();
			eram.immOffsetAccNext = r.u32();
			eram.highOffset = r.u32();
			eram.varOffsetNext = r.u32();
			eram.writeLatchNext = r.i32();
			eram.cycle = r.u64();
			eram.cycleCommit = r.u64();
			eram.cycleStartNext = r.u64();
			eram.cycleStartCurrent = r.u64();
			eram.nextCommandCycle = r.u64();
			eram.modeCurrent = r.u8();
			eram.modeNext = r.u8();
			eram.activeCurrent = r.flag();
			eram.activeNext = r.flag();
			eram.shortCurrent = r.flag();
			eram.shortNext = r.flag();
			eram.lowEffectiveAddr = r.u32();
			eram.readRawNext = r.i32();
			eram.deferredCommand = r.u8();
			eram.memoryMode = r.u8();
			eram.compress = r.flag();
			eram.staticBus = r.flag();
			// Derived ERAM mode (spacing, raw/extended flags) from the configuration fields above.
			eram.updateMode();

			rt.irq1History = r.flag();
			rt.irq1Request = r.flag();
			rt.publishedDint = r.u8();
			rt.frameCycle = r.u32();
			rt.framePaused = r.flag();

			// Program words, applied through setWord once the derived state is zeroed below.
			uint32_t words[2][PRAM_WORDS];
			for (auto& core : words)
				for (uint32_t& v : core) v = r.u32();

			for (uint8_t& b : ip.configuration) b = r.u8();
			ip.ifMode = r.u8();
			for (uint8_t& b : ip.staging) b = r.u8();
			for (int32_t& t : ip.hostTailAddress) t = r.i32();
			ip.externalClockPresent = r.flag();
			ip.iramInhibit = r.u8();
			ip.conditionalBranches = r.flag();
			ip.irq0SelectCore1 = r.flag();
			ip.irq1SelectCore1 = r.flag();
			ip.dintFrameCycles = r.u32();
			ip.m_inhibitFastPath = r.flag();
			ip.m_inhibitedFrames = r.u64();
			r.u32();	// edge count, already checked
			ip.m_edgeCount = edges;
			for (uint32_t i = 0; i < edges; ++i)
			{
				DintEdge& e = ip.m_edges[i];
				e.cycle = r.u16();
				e.before = r.u8();
				e.after = r.u8();
			}
			if (!r.ok) return 4;

			// Derived state: zero the decode and the live tables, then rebuild them word by word.
			for (unsigned c = 0; c < 2; ++c)
				for (unsigned pc = 0; pc < PRAM_WORDS; ++pc)
				{
					ip.instr[c][pc] = Instr();
					ip.m_tables[c].coef16[pc] = 0;
					ip.m_tables[c].shift[pc] = 7;
					ip.words[c][pc] = 0;
				}
			for (unsigned index = 0; index < 2 * PRAM_WORDS; ++index)
			{
				const uint32_t w = words[index >> 10][index & 0x3ff];
				if (w) ip.setWord(index, w);
			}
			for (unsigned pc = 0; pc < PRAM_WORDS; ++pc) ip.refreshEramImmediate(pc);
			ip.m_scheduleDirty = false;
			ip.cacheScheduleHash();
			++ip.m_structureGeneration;
			return 0;
		}
	};
}

namespace esp
{
	// Schedule probe (friend of Interpreter, esp_interpreter.h). Runs one lockstep frame the way
	// Interpreter::runProgram does, one stepClock per clock with no fast-forward, and records every
	// access to a resource the two cores share: the clock, the order within the clock, the core, and
	// read or write. The rule in README.md ("Kernel gate") is evaluated on that record.
	//
	// Shared resources: the GRAM ring (index iramPos + operand, identical for both cores within a
	// frame), the eight coefficient registers (mulcoeffs), varOffset and the mailbox. ERAM state and
	// IRAM are private to one core: the ERAM controller is core 1's domain and reads varOffset only,
	// so its order against core 1 is the same in every schedule.
	//
	// Order within a clock, as stepClock performs it: coefficient publication by core 0 (phase 0),
	// then by core 1 (phase 1), then the core executions, core 0 (phase 3) before core 1 (phase 4).
	template <int N>
	struct ScheduleProbe
	{
		using Ip = Interpreter<N>;
		using RuntimeT = Runtime<N>;

		static constexpr uint16_t kGram = 0;
		static constexpr uint16_t kCoef = RING_SIZE;
		static constexpr uint16_t kVarOffset = RING_SIZE + 8;
		static constexpr uint16_t kMailbox = RING_SIZE + 9;
		static constexpr uint16_t kResources = RING_SIZE + 10;
		static constexpr uint32_t kNone = ~0u;

		struct Access
		{
			uint32_t key;	// cycle * 8 + phase
			uint16_t res;
			uint8_t core;
			bool write;
		};

		struct Trace
		{
			std::vector<Access> accesses;
			uint32_t publishes = 0, executions = 0;
			// Clocks where the core's PC did not move as the probe predicted (must stay zero).
			uint32_t mismatches = 0;
		};

		struct Verdict
		{
			bool equivalent = true;
			bool finalState = false;	// the failure is in the state a frame leaves behind
			uint32_t key = 0;
			uint16_t res = 0;
			uint8_t core = 0;
		};

		// Runs one frame of 'clocks' DSP clocks from the current state (eligible state, see
		// Base::batchedFrameReady) and records its shared accesses in 'trace'.
		static void frame(Ip& ip, uint32_t clocks, Trace& trace)
		{
			RuntimeT& rt = ip.runtime();
			rt.framePaused = (ip.config(2) & 0x40) != 0;
			const bool clock = ip.dspClockRunning();
			const bool run[2] = {ip.coreRunning(0), ip.coreRunning(1)};
			const auto [fall, rise] = ip.pulseEdges(clock);
			for (unsigned c = 0; c < 2; ++c) ip.m_iramStore[c] = rt.core[c].iram;
			trace.accesses.reserve(4 * size_t(clocks));
			for (uint32_t cycle = 0; cycle < clocks; ++cycle)
			{
				rt.frameCycle = cycle;
				if (clock)
				{
					uint32_t expectMoves[2] = {0, 0}, pcBefore[2] = {rt.core[0].pc, rt.core[1].pc};
					record(ip, cycle, run, trace, expectMoves);
					ip.stepClock(run[0], run[1]);
					for (unsigned c = 0; c < 2; ++c)
					{
						if (!run[c] || cycle >= NORMAL_DECODE_END) continue;
						const bool moved = rt.core[c].pc != pcBefore[c];
						if (moved != (expectMoves[c] != 0)) ++trace.mismatches;
					}
				}
				++rt.frameCycle;
				if (rt.frameCycle == fall || rt.frameCycle == rise) ip.publishPulse(fall, rise);
			}
		}

		// Appends the accesses of one clock, in the order stepClock performs them, and sets
		// expectMoves[c] to 1 when core c executes its instruction this clock (its PC moves).
		static void record(const Ip& ip, uint32_t cycle, const bool run[2], Trace& trace, uint32_t expectMoves[2])
		{
			const RuntimeT& rt = ip.runtime();
			const bool normal = cycle < NORMAL_DECODE_END;
			const Instr* next[2] = {nullptr, nullptr};
			for (unsigned c = 0; c < 2; ++c)
			{
				const CoreRuntime& core = rt.core[c];
				if (run[c] && core.pc < PRAM_SIZE)
					next[c] = &ip.instruction(c, int32_t(core.pc) == core.pcjumpat ? unsigned(core.pcjumpto) : core.pc);
			}
			const bool stall0 = normal && next[0] && next[1] && next[0]->requestsGram && next[1]->requestsGram;
			const uint32_t base = cycle * 8;
			if (normal)
				for (unsigned c = 0; c < 2; ++c)
					if (next[c] && (next[c]->coefWriteMask & (1u << c)))
					{
						trace.accesses.push_back({base + c, uint16_t(kCoef + next[c]->coefIndex), uint8_t(c), true});
						++trace.publishes;
					}
			for (unsigned c = 0; c < 2; ++c)
			{
				if (!normal || !next[c] || (c == 0 && stall0)) continue;
				expectMoves[c] = 1;
				++trace.executions;
				const Instr& in = *next[c];
				const CoreRuntime& core = rt.core[c];
				const uint32_t key = base + 3 + c;
				const uint8_t cc = uint8_t(c);
				switch (in.op)
				{
				case Op::GramRead: trace.accesses.push_back({key, uint16_t(kGram + core.ringIndex(in.mem)), cc, false}); break;
				case Op::GramStoreReplace:
				case Op::GramStoreAdd: trace.accesses.push_back({key, uint16_t(kGram + core.ringIndex(in.mem)), cc, true}); break;
				case Op::Mul30: coefRead(trace, key, cc, uint8_t(in.coef) >> 5); break;
				case Op::Special:
					if (!in.control) break;
					if (in.sub == 6) { if (core.lastMul30) coefRead(trace, key, cc, uint8_t(in.coef) >> 5); }
					else if (in.sub == 7) { if (c == 1) trace.accesses.push_back({key, kVarOffset, cc, true}); }
					else if (in.sub == 0xa) trace.accesses.push_back({key, kMailbox, cc, true});
					break;
				default: break;
				}
			}
		}

		// coefficientValue: index 6 reads varOffset, index 7 reads register 5, others their register.
		static void coefRead(Trace& trace, uint32_t key, uint8_t core, unsigned index)
		{
			const uint16_t res = index == 6 ? kVarOffset : uint16_t(kCoef + (index == 7 ? 5 : index));
			trace.accesses.push_back({key, res, core, false});
		}

		// The equivalence rule (README.md, "Kernel gate"). The lockstep schedule is the order of the
		// records; core-major is core 1's whole frame, then core 0's. A read is equivalent when both
		// schedules give it the same write instance: the last write before it in lockstep, against the
		// last write of its core-major order (core 1: its own last write; core 0: its own last write,
		// else core 1's final write; none means the value at the start of the frame). The final value
		// of every resource must come from the same write instance in both schedules.
		static Verdict equivalent(const Trace& trace)
		{
			const size_t n = trace.accesses.size();
			std::vector<uint32_t> finalBy[2] = {std::vector<uint32_t>(kResources, kNone), std::vector<uint32_t>(kResources, kNone)};
			for (size_t i = 0; i < n; ++i)
			{
				const Access& a = trace.accesses[i];
				if (a.write) finalBy[a.core][a.res] = uint32_t(i);
			}
			std::vector<uint32_t> lastAll(kResources, kNone), lastBy[2] = {std::vector<uint32_t>(kResources, kNone), std::vector<uint32_t>(kResources, kNone)};
			for (size_t i = 0; i < n; ++i)
			{
				const Access& a = trace.accesses[i];
				if (a.write)
				{
					lastAll[a.res] = uint32_t(i);
					lastBy[a.core][a.res] = uint32_t(i);
					continue;
				}
				const uint32_t lockstep = lastAll[a.res];
				const uint32_t coreMajor = a.core == 1 ? lastBy[1][a.res]
					: lastBy[0][a.res] != kNone ? lastBy[0][a.res] : finalBy[1][a.res];
				if (lockstep != coreMajor) return {false, false, a.key, a.res, a.core};
			}
			for (uint16_t r = 0; r < kResources; ++r)
			{
				const uint32_t coreMajor = finalBy[0][r] != kNone ? finalBy[0][r] : finalBy[1][r];
				if (lastAll[r] != coreMajor) return {false, true, 0, r, 0};
			}
			return {};
		}
	};
}

namespace
{
	class ChipBase
	{
	public:
		virtual ~ChipBase() = default;
		virtual void reset() = 0;
		virtual void hostWrite(uint32_t address, uint8_t value) = 0;
		virtual uint8_t hostRead(uint32_t address) const = 0;
		virtual uint32_t readHostReg() const = 0;
		virtual void writePMem(uint16_t byteAddress, uint8_t value) = 0;
		virtual void writePMem32(uint16_t wordIndex, uint32_t value) = 0;
		virtual uint8_t config(unsigned index) const = 0;
		virtual void setExternalClock(bool present) = 0;
		virtual void setDintFrameCycles(uint32_t cycles) = 0;
		virtual void setEramCompression(bool compress) = 0;
		virtual void setInhibitFastPath(bool enable) = 0;
		virtual void setReceive(EspNativeReceiveFn fn, void* ctx) = 0;
		virtual void writeGram(int32_t value, uint8_t offset) = 0;
		virtual int32_t readGram(uint8_t offset) const = 0;
		virtual void writeIram(uint32_t core, int32_t value, uint8_t offset) = 0;
		virtual int32_t readIram(uint32_t core, uint8_t offset) const = 0;
		virtual void runProgram(uint32_t clocks) = 0;
		virtual void sync() = 0;
		virtual void runAudioFrames(
			uint32_t frames, uint32_t clocks, const int32_t* inWords, const int32_t* extIn,
			int32_t* dacOuts, int32_t* dmaOuts, uint64_t& outEdges, uint64_t& outFalls) = 0;
		virtual void runAudioFrame(
			uint32_t clocks,
			const int32_t* inWords,
			const int32_t* extIn,
			int32_t dacOuts[8],
			int32_t dmaOuts[8],
			uint64_t& outEdges,
			uint64_t& outFalls) = 0;
		virtual uint8_t readDint() const = 0;
		virtual uint32_t dintEdgeCount() const = 0;
		virtual void dintEdge(uint32_t i, uint32_t out[3]) const = 0;
		virtual void drainDintEdges() = 0;
		virtual uint64_t inhibitedFrames() const = 0;
		virtual void stats(uint64_t out[9]) const = 0;
		virtual std::string dumpState(uint32_t frame, uint32_t clocks) const = 0;
		virtual bool exportImage(std::vector<uint8_t>& out) const = 0;
		virtual int importImage(const uint8_t* data, size_t len) = 0;
		virtual const std::string& gateReport() const = 0;
	};

	// Static schedule rule for programs with data-dependent branches (README "Kernel gate", "Data-dependent
	// branches"). It is path-insensitive: it holds for every path the program can take, so it needs no probe.
	// The argument, in short:
	//  - Every branch is a forward jump (target >= pc + 3), and no other branch lies on pc+1 or pc+2. A taken
	//    branch at p runs p, p+1, p+2 and then its target at slot p+3, so the PCs a core executes strictly
	//    increase, and the PCs it skips are exactly those jumped over.
	//  - Core 1 never stalls: the clock at which it executes pc is the number of PCs it executed before pc,
	//    which is at most pc. Core 0 can stall, so its clock at pc is at least the number of PCs it executed
	//    before pc, which is at least pc - F0(pc), where F0(pc) is the most PCs skipped below pc on any path.
	//  - If every access of core 1 to a shared resource is at a clock before every access of core 0 to it, then
	//    on every path core 0 sees only core 1's writes that core-major order also gives it (core 1's last write,
	//    or the value at the frame start when there is none), core 1 never sees a core 0 write, and the last
	//    writer of each resource is the same. A resource written by neither core in the frame is order-free.
	template <int N>
	struct BranchRule
	{
		using Ip = esp::Interpreter<N>;
		using Res = esp::ScheduleProbe<N>;

		struct Verdict
		{
			bool holds;
			std::string text;
		};

		static unsigned targetOf(const esp::Instr& in, bool conditional)
		{
			return in.word & (conditional ? 0x3ffu : 0xffu);
		}

		static std::string resourceName(unsigned r)
		{
			if (r < Res::kCoef) return "GRAM slot " + std::to_string(r);
			if (r < Res::kVarOffset) return "coefficient " + std::to_string(r - Res::kCoef);
			if (r == Res::kVarOffset) return "varOffset";
			return "mailbox";
		}

		static Verdict check(const Ip& ip)
		{
			const bool conditional = ip.conditionalBranchesEnabled();
			unsigned branches[2] = {0, 0};
			for (unsigned c = 0; c < 2; ++c)
				for (unsigned pc = 0; pc < esp::PRAM_SIZE; ++pc)
				{
					const esp::Instr& in = ip.instruction(c, pc);
					if (!esp::isBranch(in)) continue;
					++branches[c];
					const unsigned target = targetOf(in, conditional);
					if (target < pc + 3 || target >= esp::PRAM_SIZE)
						return {false, "branches: rule fails: core " + std::to_string(c) + " branch at pc " + std::to_string(pc) + " is not a forward jump"};
					for (unsigned k = 1; k <= 2; ++k)
						if (pc + k < esp::PRAM_SIZE && esp::isBranch(ip.instruction(c, pc + k)))
							return {false, "branches: rule fails: core " + std::to_string(c) + " branches at pc " + std::to_string(pc) + " and " + std::to_string(pc + k) + " overlap"};
				}

			// skipped[c][pc]: the most PCs below pc skipped on any path that executes pc, or -1 when no path does.
			// Edges: pc -> pc+1. A taken branch at p redirects to its target after the PC that comes before the
			// redirect slot, x = p+1 or x = p+2: x = p+2 without a stall (the target runs at slot p+3), x = p+1
			// when a GRAM stall follows the branch (stallGram ages a pending jump by one while the PC waits). So
			// the executed PCs go x -> target and the PCs x+1..target-1 are skipped.
			constexpr int kNone = -1;
			std::vector<int> skipped[2] = {std::vector<int>(esp::PRAM_SIZE, kNone), std::vector<int>(esp::PRAM_SIZE, kNone)};
			// mulBefore[c][pc]: some path may execute a MUL30 immediately before pc (the control-6 read guard).
			std::vector<char> mulBefore[2] = {std::vector<char>(esp::PRAM_SIZE, 0), std::vector<char>(esp::PRAM_SIZE, 0)};
			for (unsigned c = 0; c < 2; ++c)
			{
				auto& s = skipped[c];
				auto& m = mulBefore[c];
				s[0] = 0;
				for (unsigned x = 0; x < esp::PRAM_SIZE; ++x)
				{
					const bool mul = ip.instruction(c, x).op == esp::Op::Mul30;
					if (x + 1 < esp::PRAM_SIZE && mul) m[x + 1] = 1;
					if (s[x] == kNone) continue;
					if (x + 1 < esp::PRAM_SIZE) s[x + 1] = std::max(s[x + 1], s[x]);
					for (unsigned k = 1; k <= 2; ++k)
					{
						if (x < k) continue;
						const unsigned p = x - k;
						const esp::Instr& in = ip.instruction(c, p);
						if (!esp::isBranch(in)) continue;
						const unsigned t = targetOf(in, conditional);	// t >= p + 3 > x, checked above
						s[t] = std::max(s[t], s[x] + int(t - x - 1));
						if (mul) m[t] = 1;
					}
				}
			}

			// Per resource: the largest PC of a core 1 access, the smallest clock lower bound of a core 0 access,
			// and whether either core writes the resource in the frame.
			const unsigned kRes = Res::kResources;
			std::vector<int> maxPc1(kRes, -1), minClock0(kRes, 1 << 30);
			std::vector<char> hasAccess[2] = {std::vector<char>(kRes, 0), std::vector<char>(kRes, 0)};
			std::vector<char> written(kRes, 0);
			for (unsigned c = 0; c < 2; ++c)
				for (unsigned pc = 0; pc < esp::PRAM_SIZE; ++pc)
				{
					if (skipped[c][pc] == kNone) continue;
					const esp::Instr& in = ip.instruction(c, pc);
					const int lower = int(pc) - skipped[c][pc];
					auto touch = [&](unsigned res, bool write) {
						hasAccess[c][res] = 1;
						if (c == 1) maxPc1[res] = std::max(maxPc1[res], int(pc));
						else minClock0[res] = std::min(minClock0[res], lower);
						if (write) written[res] = 1;
					};
					if (in.requestsGram) touch(ip.runtime().core[c].ringIndex(in.mem), in.op != esp::Op::GramRead);
					if (in.coefWriteMask & (1u << c)) touch(Res::kCoef + in.coefIndex, true);
					const unsigned index = uint8_t(in.coef) >> 5;
					const unsigned coefRes = index == 6 ? Res::kVarOffset : Res::kCoef + (index == 7 ? 5 : index);
					if (in.op == esp::Op::Mul30) touch(coefRes, false);
					if (in.op == esp::Op::Special && in.control)
					{
						if (in.sub == 6 && mulBefore[c][pc]) touch(coefRes, false);
						if (in.sub == 7 && c == 1) touch(Res::kVarOffset, true);
						if (in.sub == 0xa) touch(Res::kMailbox, true);
					}
				}

			unsigned constrained = 0;
			for (unsigned r = 0; r < kRes; ++r)
			{
				if (!hasAccess[0][r] || !hasAccess[1][r] || !written[r]) continue;
				++constrained;
				if (maxPc1[r] >= minClock0[r])
					return {false, "branches: rule fails: " + resourceName(r) + ": core 1 access at pc " + std::to_string(maxPc1[r]) +
						" is not before core 0 access with clock bound " + std::to_string(minClock0[r])};
			}
			return {true, "branches: static order rule holds (core 0 branches " + std::to_string(branches[0]) + ", core 1 branches " +
				std::to_string(branches[1]) + ", " + std::to_string(constrained) + " shared resources ordered)"};
		}
	};

	// Kernel gate. A kernel runs core 1's whole frame and then core 0's (esp_jit_emitter.h emit(), and
	// Interpreter::runSequential, the same schedule); the lockstep interpreter interleaves the cores
	// clock by clock. The gate lets kernels run for a program only when, for the frame the probe
	// records, the schedules agree on every shared access (ScheduleProbe::equivalent, README.md "Kernel
	// gate"), and when no branch of the program can depend on data (then every frame has that schedule).
	//
	// The probe frame is a real lockstep frame, so the decision costs nothing in accuracy. It is taken
	// from an eligible state (Base::batchedFrameReady: a kernel could run there), and the decision is
	// cached on what it depends on: the program structure (structureGeneration), the clock count, the
	// conditional-branch flag (a host write that does not bump the generation), and the register index
	// of every control-6 word (its coefficient byte is live data, see structureOf). Any other change
	// keeps the decision.
	template <int N>
	class KernelGate
	{
	public:
		enum class Step { Kernels, Lockstep, Probed };
		using Probe = esp::ScheduleProbe<N>;

		void markPramDirty() { m_pramDirty = true; }

		// Decides how the next frame of 'clocks' clocks runs. Probed: the frame has already run (the probe
		// is a lockstep frame) and the caller must not run it again.
		Step before(esp::Interpreter<N>& ip, uint32_t clocks, const std::vector<uint32_t>& content)
		{
			const auto fresh = [&] { return m_valid && ip.structureGeneration() == m_structure && clocks == m_clocks && ip.conditionalBranchesEnabled() == m_conditional && (!m_pramDirty || sub6Unchanged(ip)); };
			if (fresh()) return decide(ip, clocks);
			// A verdict reached before for the same program, clocks and register indexes still stands.
			collectSub6(ip);
			for (const auto& v : m_verdicts)
				if (v.clocks == clocks && v.conditional == ip.conditionalBranchesEnabled() && v.index == m_sub6Index && v.content == content)
				{
					m_structure = ip.structureGeneration(); m_clocks = clocks; m_conditional = v.conditional;
					m_pramDirty = false; m_valid = true; m_open = v.open; m_report = v.report;
					return m_open ? Step::Kernels : Step::Lockstep;
				}
			const Step step = decide(ip, clocks);
			if (m_valid)
			{
				if (m_verdicts.size() >= 64) m_verdicts.erase(m_verdicts.begin());
				m_verdicts.push_back({content, m_sub6Index, clocks, m_conditional, m_open, m_report});
			}
			return step;
		}

	private:
		struct Known { std::vector<uint32_t> content; std::vector<uint8_t> index; uint32_t clocks; bool conditional, open; std::string report; };
		std::vector<Known> m_verdicts;
		Step decide(esp::Interpreter<N>& ip, uint32_t clocks)
		{
			const uint64_t structure = ip.structureGeneration();
			const bool conditional = ip.conditionalBranchesEnabled();
			if (m_valid && structure == m_structure && clocks == m_clocks && conditional == m_conditional && (!m_pramDirty || sub6Unchanged(ip)))
			{
				m_pramDirty = false;
				return m_open ? Step::Kernels : Step::Lockstep;
			}
			m_valid = false;
			if (clocks == 0 || clocks > esp::FRAME_CLOCKS || !ip.batchedFrameReady())
			{
				const char* why = clocks == 0 || clocks > esp::FRAME_CLOCKS ? "clock count out of range" : ip.batchedFrameBlocker();
				m_report = std::string("not ready: ") + (why ? why : "?");
				return Step::Lockstep;
			}
			m_structure = structure;
			m_clocks = clocks;
			m_conditional = conditional;
			collectSub6(ip);
			m_pramDirty = false;
			m_open = false;
			m_valid = true;
			m_report = "";
			if (conditional && hasDataDependentBranch(ip))
			{
				// The schedule depends on data here, so no single probe frame decides it: the static
				// rule (BranchRule) decides it for every path.
				const auto branch = BranchRule<N>::check(ip);
				m_report = branch.text;
				m_open = branch.holds;
				return m_open ? Step::Kernels : Step::Lockstep;
			}
			typename Probe::Trace trace;
			Probe::frame(ip, clocks, trace);
			const auto verdict = Probe::equivalent(trace);
			m_open = trace.mismatches == 0 && verdict.equivalent;
			m_report = report(trace, verdict);
			return Step::Probed;
		}

	public:
		const std::string& report() const { return m_report; }

	private:
		bool m_valid = false;
		bool m_pramDirty = true;
		uint64_t m_structure = 0;
		uint32_t m_clocks = 0;
		bool m_conditional = false;
		bool m_open = false;
		// Control-6 words of both cores (position, core) and the register index each read takes.
		std::vector<std::pair<uint16_t, uint8_t>> m_sub6;
		std::vector<uint8_t> m_sub6Index;
		std::string m_report;


		static uint16_t sub6Position(unsigned core, unsigned pc) { return uint16_t(core * esp::PRAM_WORDS + pc); }

		void collectSub6(const esp::Interpreter<N>& ip)
		{
			m_sub6.clear();
			m_sub6Index.clear();
			for (unsigned c = 0; c < 2; ++c)
				for (unsigned pc = 0; pc < esp::PRAM_SIZE; ++pc)
				{
					const esp::Instr& in = ip.instruction(c, pc);
					if (in.control && in.sub == 6)
					{
						m_sub6.push_back({sub6Position(c, pc), uint8_t(c)});
						m_sub6Index.push_back(uint8_t(uint8_t(in.coef) >> 5));
					}
				}
		}

		bool sub6Unchanged(const esp::Interpreter<N>& ip) const
		{
			for (size_t i = 0; i < m_sub6.size(); ++i)
			{
				const unsigned c = m_sub6[i].second, pc = m_sub6[i].first - c * esp::PRAM_WORDS;
				if (uint8_t(uint8_t(ip.instruction(c, pc).coef) >> 5) != m_sub6Index[i]) return false;
			}
			return true;
		}

		static bool hasDataDependentBranch(const esp::Interpreter<N>& ip)
		{
			for (unsigned c = 0; c < 2; ++c)
				for (unsigned pc = 0; pc < esp::PRAM_SIZE; ++pc)
				{
					const esp::Instr& in = ip.instruction(c, pc);
					if (esp::isBranch(in) && in.sub < 3) return true;
				}
			return false;
		}

		static std::string report(const typename Probe::Trace& trace, const typename Probe::Verdict& v)
		{
			std::string s = "probe: " + std::to_string(trace.executions) + " executions, " + std::to_string(trace.publishes) +
				" coefficient publications, " + std::to_string(trace.accesses.size()) + " shared accesses, " +
				std::to_string(trace.mismatches) + " pc mismatches; ";
			if (v.equivalent) return s + "rule holds";
			if (v.finalState) return s + "rule fails in the final state of resource " + std::to_string(v.res);
			return s + "rule fails: resource " + std::to_string(v.res) + " read by core " + std::to_string(v.core) +
				" at key " + std::to_string(v.key);
		}
	};

	template <int N>
	class Chip final : public ChipBase
	{
	public:
		explicit Chip(bool background, bool jit) : m_jit(jit)
		{
			d.setEngine(jit ? esp::Engine::Jit : esp::Engine::Interpreter);
			d.setBackgroundCompile(background);
			const char* gate = std::getenv("ESP_NATIVE_GATE");
			m_gateOff = gate && std::strcmp(gate, "off") == 0;
			m_gateLockstep = gate && std::strcmp(gate, "lockstep") == 0;
		}

		void reset() override { d.reset(); m_gate.markPramDirty(); }
		void hostWrite(uint32_t a, uint8_t v) override { d.hostWrite(a, v); m_gate.markPramDirty(); }
		uint8_t hostRead(uint32_t a) const override { return d.hostRead(a); }
		uint32_t readHostReg() const override { return d.readHostReg(); }
		void writePMem(uint16_t a, uint8_t v) override { d.writePMem(a, v); m_gate.markPramDirty(); }
		void writePMem32(uint16_t i, uint32_t v) override { d.writePMem32(i, v); m_gate.markPramDirty(); }
		uint8_t config(unsigned i) const override { return d.config(i); }
		void setExternalClock(bool p) override { d.setExternalClockPresent(p); }
		void setDintFrameCycles(uint32_t c) override { d.setDintFrameCycles(c); }
		void setEramCompression(bool c) override { d.setEramCompression(c); }
		void setInhibitFastPath(bool e) override { d.interpreter().setInhibitFastPath(e); }
		void setReceive(EspNativeReceiveFn fn, void* ctx) override
		{
			if (!fn)
			{
				d.setReceiveInput(nullptr);
				return;
			}
			d.setReceiveInput([fn, ctx](uint8_t operand) { return fn(ctx, operand); });
		}
		void writeGram(int32_t v, uint8_t o) override { d.writeGRAM(v, o); }
		int32_t readGram(uint8_t o) const override { return d.readGRAM(o); }
		void writeIram(uint32_t core, int32_t v, uint8_t o) override
		{
			if (core == 0) d.writeIRAM0(v, o);
			else d.writeIRAM1(v, o);
		}
		int32_t readIram(uint32_t core, uint8_t o) const override
		{
			return core == 0 ? d.readIRAM0(o) : d.readIRAM1(o);
		}
		void runProgram(uint32_t clocks) override
		{
			// Both engines (this one and the Rust interpreter) rotate the accumulator delay lines to
			// head 0 at every call: exact, keeps their states identical, and lets kernels run from a
			// state reached with another head phase (for example a restored one).
			d.interpreter().normalizePipelineHeads();
			if (m_jit && m_gateOff) d.setEngine(esp::Engine::Jit);
			else if (m_jit && m_gateLockstep) d.setEngine(esp::Engine::Interpreter);
			else if (m_jit)
			{
				// A program that is still changing runs in lockstep whatever the gate says.
				if (d.settling(clocks)) { d.setEngine(esp::Engine::Jit); d.runProgram(clocks); return; }
				switch (m_gate.before(d.interpreter(), clocks, d.content()))
				{
				case KernelGate<N>::Step::Probed: return;	// the probe ran this frame in lockstep
				case KernelGate<N>::Step::Kernels: d.setEngine(esp::Engine::Jit); break;
				case KernelGate<N>::Step::Lockstep: d.setEngine(esp::Engine::Interpreter); break;
				}
			}
			d.runProgram(clocks);
		}
		const std::string& gateReport() const override { return m_gate.report(); }
		void sync() override { d.sync(); }
		void runAudioFrame(
			uint32_t clocks,
			const int32_t* inWords,
			const int32_t* extIn,
			int32_t dacOuts[8],
			int32_t dmaOuts[8],
			uint64_t& outEdges,
			uint64_t& outFalls) override
		{
			runProgram(clocks);
			for (uint32_t i = 0; i < 8; ++i)
			{
				dacOuts[i] = int32_t(uint32_t(d.readGRAM(uint8_t(0xa0 + i * 2))) << 8);
				dmaOuts[i] = int32_t(uint32_t(d.readGRAM(uint8_t(0x90 + i * 2))) << 8);
			}
			if (inWords)
			{
				for (uint32_t i = 0; i < 8; ++i)
					d.writeGRAM(inWords[i] >> 8, uint8_t(0x20 + i * 2));
			}
			else
			{
				for (uint32_t i = 0; i < 8; ++i)
					d.writeGRAM(0, uint8_t(0x20 + i * 2));
			}
			if (extIn)
			{
				d.writeGRAM(extIn[0] >> 8, 0x10);
				d.writeGRAM(extIn[1] >> 8, 0x12);
			}
			d.sync();
			countEdges(outEdges, outFalls);
		}
		void countEdges(uint64_t& outEdges, uint64_t& outFalls)
		{
			const uint32_t n = d.dintEdgeCount();
			outEdges = n;
			outFalls = 0;
			for (uint32_t i = 0; i < n; ++i)
			{
				const auto& e = d.dintEdge(i);
				outFalls += uint64_t((e.before & 1u) != 0 && (e.after & 1u) == 0);
			}
			if (n > 0)
				d.drainDintEdges();
		}
		void runAudioFrames(
			uint32_t frames, uint32_t clocks, const int32_t* inWords, const int32_t* extIn,
			int32_t* dacOuts, int32_t* dmaOuts, uint64_t& outEdges, uint64_t& outFalls) override
		{
			outEdges = outFalls = 0;
			for (uint32_t f = 0; f < frames;)
			{
				const esp::AudioFrames io{inWords + 8 * f, extIn ? extIn + 2 * f : nullptr, dacOuts + 8 * f, dmaOuts + 8 * f};
				// Most frames follow one that ran on a second-tier kernel, with no host access in between.
				uint32_t n = f ? d.runSteady(frames - f, io) : 0;
				uint64_t edges = 0, falls = 0;
				if (n)
					countEdges(edges, falls);
				else
				{
					runAudioFrame(clocks, io.in, io.external, io.dac, io.dma, edges, falls);
					n = 1;
				}
				f += n;
				outEdges += edges;
				outFalls += falls;
			}
		}
		uint8_t readDint() const override { return d.readDint(); }
		uint32_t dintEdgeCount() const override { return d.dintEdgeCount(); }
		void dintEdge(uint32_t i, uint32_t out[3]) const override
		{
			const auto& e = d.dintEdge(i);
			out[0] = e.cycle;
			out[1] = e.before;
			out[2] = e.after;
		}
		void drainDintEdges() override { d.drainDintEdges(); }
		uint64_t inhibitedFrames() const override { return d.interpreter().inhibitedFrames(); }
		void stats(uint64_t out[9]) const override
		{
			const auto& s = d.statistics();
			out[0] = s.interpreted;
			out[1] = s.native;
			out[2] = s.compiles;
			out[3] = s.adopted;
			out[4] = s.failed;
			const auto second = d.secondTierStatistics();
			std::copy(second.begin(), second.end(), out + 5);
		}
		std::string dumpState(uint32_t frame, uint32_t clocks) const override;
		bool exportImage(std::vector<uint8_t>& out) const override { return esp::StateImage<N>::write(d.interpreter(), out); }
		int importImage(const uint8_t* data, size_t len) override
		{
			m_gate.markPramDirty();
			d.stateChanged();
			return esp::StateImage<N>::read(d.interpreter(), data, len);
		}

	private:
		esp::Dispatcher<N> d;
		bool m_jit;
		// ESP_NATIVE_GATE=off: kernels run without the gate. A diagnostic for the corpus tests (it shows the
		// divergences the gate prevents); never set in production.
		bool m_gateOff = false;
		// ESP_NATIVE_GATE=lockstep: the lockstep interpreter always (the gate's closed decision), for timing comparisons.
		bool m_gateLockstep = false;
		KernelGate<N> m_gate;
	};

	// Same field order and formats as esp_ref.cpp's dumpState.
	template <int N>
	std::string Chip<N>::dumpState(uint32_t frame, uint32_t clocks) const
	{
		std::string s;
		auto put = [&s](const char* fmt, auto... args)
		{
			char buf[512];
			std::snprintf(buf, sizeof(buf), fmt, args...);
			s += buf;
		};
		const auto& rt = d.runtime();
		put("F %u clocks=%u\n", frame, clocks);
		s += "IRAM0";
		for (int32_t v : rt.core[0].iram) put(" %d", v);
		s += "\nIRAM1";
		for (int32_t v : rt.core[1].iram) put(" %d", v);
		s += "\nGRAM";
		for (int32_t v : rt.gram) put(" %d", v);
		put("\nPOS %u %u\n", unsigned(rt.core[0].iramPos), unsigned(rt.core[1].iramPos));
		for (unsigned c = 0; c < 2; ++c)
		{
			const auto& k = rt.core[c];
			put("CORE %u pc=%u jat=%d jto=%d lmi=%d lct=%d lm30=%d skP=%u skN=%u prR=%u prV=%u cmpP=%d cmpN=%d dint=%d irq1=%d\n",
				c, k.pc, k.pcjumpat, k.pcjumpto, k.lastMulInputA, k.lastCoefficientTransform, k.lastMul30 ? 1 : 0,
				unsigned(k.skipfieldPos), unsigned(k.skipfieldNeg), unsigned(k.predicateReady), unsigned(k.predicateValues),
				k.comparePending ? 1 : 0, k.compareNegative ? 1 : 0, int(k.dintPin), k.irq1Sign ? 1 : 0);
			const esp::Accumulator* acc[2] = {&k.accA, &k.accB};
			const char* names[2] = {"A", "B"};
			for (unsigned a = 0; a < 2; ++a)
				put("ACC %u %s acc=%d hist=%d,%d,%d head=%d oc=%d\n", c, names[a], acc[a]->acc, acc[a]->hist[0],
					acc[a]->hist[1], acc[a]->hist[2], acc[a]->head, acc[a]->outputClear ? 1 : 0);
		}
		s += "MUL";
		for (int32_t v : rt.mulcoeffs) put(" %d", v);
		put("\nMBOX %d %d %d %d\n", rt.mailbox[0], rt.mailbox[1], rt.mailbox[2], rt.mailbox[3]);
		const auto& q = rt.eram;
		put("ERAM mm=%d cmp=%d sb=%d pos=%u cyc=%llu cyccommit=%llu csn=%llu csc=%llu ncc=%llu mc=%d mn=%d ac=%d an=%d sc=%d sn=%d "
			"lea=%u rrn=%d rl=%d wl=%d wln=%d vo=%d rp=%u rpn=%u wpn=%u ea=%u ioan=%u ho=%u von=%u dc=%d act=%d\n",
			int(q.memoryMode), q.compress ? 1 : 0, q.staticBus ? 1 : 0, q.pos, (unsigned long long)q.cycle,
			(unsigned long long)q.cycleCommit, (unsigned long long)q.cycleStartNext, (unsigned long long)q.cycleStartCurrent,
			(unsigned long long)q.nextCommandCycle, int(q.modeCurrent), int(q.modeNext), q.activeCurrent ? 1 : 0,
			q.activeNext ? 1 : 0, q.shortCurrent ? 1 : 0, q.shortNext ? 1 : 0, q.lowEffectiveAddr, q.readRawNext,
			q.readLatch, q.writeLatch, q.writeLatchNext, q.varOffset, unsigned(q.readPacked), unsigned(q.readPackedNext),
			unsigned(q.writePackedNext), q.effectiveAddr, q.immOffsetAccNext, q.highOffset, q.varOffsetNext,
			int(q.deferredCommand), q.active() ? 1 : 0);
		{
			uint64_t hm = 1469598103934665603ull, hp = 1469598103934665603ull;
			for (size_t i = 0; i < q.size; ++i)
			{
				hm ^= uint32_t(q.memory.get()[i]);
				hm *= 1099511628211ull;
				hp ^= q.packed.get()[i];
				hp *= 1099511628211ull;
			}
			put("ERAMHASH %llu %llu\n", (unsigned long long)hm, (unsigned long long)hp);
		}
		put("HOST %u", d.readHostReg());
		for (uint32_t a = 0; a < 4; ++a) put(" %u", unsigned(d.hostRead(a)));
		s += "\nCFG";
		for (unsigned i = 0; i < 8; ++i) put(" %u", unsigned(d.config(i)));
		put("\nDINT %u inh=%llu", unsigned(d.readDint()), (unsigned long long)inhibitedFrames());
		for (unsigned i = 0; i < d.dintEdgeCount(); ++i)
			put(" (%u,%u,%u)", unsigned(d.dintEdge(i).cycle), unsigned(d.dintEdge(i).before), unsigned(d.dintEdge(i).after));
		s += "\n";
		return s;
	}

	ChipBase* asChip(EspNativeChip* c) { return reinterpret_cast<ChipBase*>(c); }
	const ChipBase* asChip(const EspNativeChip* c) { return reinterpret_cast<const ChipBase*>(c); }
}

extern "C" {

EspNativeChip* esp_native_create(uint32_t lg2, int engine, int background)
{
	const bool jit = engine != 0;
	const bool bg = background != 0;
	ChipBase* chip = nullptr;
	switch (lg2)
	{
	case 0: chip = new Chip<0>(bg, jit); break;
	case 17: chip = new Chip<17>(bg, jit); break;
	case 18: chip = new Chip<18>(bg, jit); break;
	case 19: chip = new Chip<19>(bg, jit); break;
	default: return nullptr;
	}
	return reinterpret_cast<EspNativeChip*>(chip);
}

void esp_native_destroy(EspNativeChip* chip) { delete asChip(chip); }
void esp_native_reset(EspNativeChip* chip) { asChip(chip)->reset(); }
void esp_native_host_write(EspNativeChip* chip, uint32_t address, uint8_t value) { asChip(chip)->hostWrite(address, value); }
uint8_t esp_native_host_read(const EspNativeChip* chip, uint32_t address) { return asChip(chip)->hostRead(address); }
uint32_t esp_native_read_host_reg(const EspNativeChip* chip) { return asChip(chip)->readHostReg(); }
void esp_native_write_pmem(EspNativeChip* chip, uint16_t byte_address, uint8_t value) { asChip(chip)->writePMem(byte_address, value); }
void esp_native_write_pmem32(EspNativeChip* chip, uint16_t word_index, uint32_t value) { asChip(chip)->writePMem32(word_index, value); }
uint8_t esp_native_config(const EspNativeChip* chip, uint32_t index) { return asChip(chip)->config(index); }
void esp_native_set_external_clock(EspNativeChip* chip, int present) { asChip(chip)->setExternalClock(present != 0); }
void esp_native_set_dint_frame_cycles(EspNativeChip* chip, uint32_t cycles) { asChip(chip)->setDintFrameCycles(cycles); }
void esp_native_set_eram_compression(EspNativeChip* chip, int compress) { asChip(chip)->setEramCompression(compress != 0); }
void esp_native_set_inhibit_fast_path(EspNativeChip* chip, int enable) { asChip(chip)->setInhibitFastPath(enable != 0); }
void esp_native_set_receive(EspNativeChip* chip, EspNativeReceiveFn fn, void* ctx) { asChip(chip)->setReceive(fn, ctx); }
void esp_native_clear_receive(EspNativeChip* chip) { asChip(chip)->setReceive(nullptr, nullptr); }
void esp_native_write_gram(EspNativeChip* chip, int32_t value, uint8_t offset) { asChip(chip)->writeGram(value, offset); }
int32_t esp_native_read_gram(const EspNativeChip* chip, uint8_t offset) { return asChip(chip)->readGram(offset); }
void esp_native_write_iram(EspNativeChip* chip, uint32_t core, int32_t value, uint8_t offset) { asChip(chip)->writeIram(core, value, offset); }
int32_t esp_native_read_iram(const EspNativeChip* chip, uint32_t core, uint8_t offset) { return asChip(chip)->readIram(core, offset); }
void esp_native_run_program(EspNativeChip* chip, uint32_t clocks) { asChip(chip)->runProgram(clocks); }
void esp_native_sync(EspNativeChip* chip) { asChip(chip)->sync(); }
void esp_native_run_audio_frame(
	EspNativeChip* chip,
	uint32_t clocks,
	const int32_t in_words[8],
	const int32_t ext_in[2],
	int32_t dac_outs[8],
	int32_t dma_outs[8],
	uint64_t* out_edges,
	uint64_t* out_falls)
{
	asChip(chip)->runAudioFrame(clocks, in_words, ext_in, dac_outs, dma_outs, *out_edges, *out_falls);
}
void esp_native_run_audio_frames(
	EspNativeChip* chip,
	uint32_t frames,
	uint32_t clocks,
	const int32_t* in_words,
	const int32_t* ext_in,
	int32_t* dac_outs,
	int32_t* dma_outs,
	uint64_t* out_edges,
	uint64_t* out_falls)
{
	asChip(chip)->runAudioFrames(frames, clocks, in_words, ext_in, dac_outs, dma_outs, *out_edges, *out_falls);
}
uint8_t esp_native_read_dint(const EspNativeChip* chip) { return asChip(chip)->readDint(); }
uint32_t esp_native_dint_edge_count(const EspNativeChip* chip) { return asChip(chip)->dintEdgeCount(); }
void esp_native_dint_edge(const EspNativeChip* chip, uint32_t i, uint32_t out[3]) { asChip(chip)->dintEdge(i, out); }
void esp_native_drain_dint_edges(EspNativeChip* chip) { asChip(chip)->drainDintEdges(); }
uint64_t esp_native_inhibited_frames(const EspNativeChip* chip) { return asChip(chip)->inhibitedFrames(); }
void esp_native_stats(const EspNativeChip* chip, uint64_t out[9]) { asChip(chip)->stats(out); }

size_t esp_native_dump_state(const EspNativeChip* chip, uint32_t frame, uint32_t clocks, char* buf, size_t cap)
{
	const std::string s = asChip(chip)->dumpState(frame, clocks);
	if (buf && cap)
	{
		const size_t n = s.size() < cap ? s.size() : cap - 1;
		std::memcpy(buf, s.data(), n);
		buf[n] = '\0';
	}
	return s.size();
}

size_t esp_native_export_image(const EspNativeChip* chip, uint8_t* buf, size_t cap)
{
	std::vector<uint8_t> image;
	if (!asChip(chip)->exportImage(image)) return static_cast<size_t>(-1);
	if (buf && cap)
	{
		const size_t n = image.size() < cap ? image.size() : cap;
		std::memcpy(buf, image.data(), n);
	}
	return image.size();
}

int esp_native_import_image(EspNativeChip* chip, const uint8_t* buf, size_t len)
{
	if (!buf || !len) return 3;
	return asChip(chip)->importImage(buf, len);
}

size_t esp_native_gate_report(const EspNativeChip* chip, char* buf, size_t cap)
{
	const std::string& s = asChip(chip)->gateReport();
	if (buf && cap)
	{
		const size_t n = s.size() < cap ? s.size() : cap - 1;
		std::memcpy(buf, s.data(), n);
		buf[n] = '\0';
	}
	return s.size();
}

}
