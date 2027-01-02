// SPDX-License-Identifier: GPL-3.0-only
// Prints gearmulator's recordings of a real ESP2 (its esp/tests/fixtures) as one line of numbers per
// case, for ../chip_recordings.rs, which describes the lines. Built by fetch.sh.
#include <cstdint>
#include <cstdio>
#include <iterator>

#include "fixtures/esp_audit_fixtures.h"
#include "fixtures/esp_broadcast_fixtures.h"
#include "fixtures/esp_config_fixtures.h"
#include "fixtures/esp_firmware_eram_fixtures.h"
#include "fixtures/esp_hardware_fixtures.h"
#include "fixtures/esp_host_fixtures.h"
#include "fixtures/esp_inhibit_fixtures.h"
#include "fixtures/esp_jp_overlap_fixtures.h"
#include "fixtures/esp_partial_read_fixtures.h"
#include "fixtures/esp_pipeline_fixtures.h"
#include "fixtures/esp_queue_config_fixtures.h"
#include "fixtures/esp_queue_host_fixtures.h"
#include "fixtures/esp_rotation_entry_fixtures.h"
#include "fixtures/esp_rotation_fixtures.h"
#include "fixtures/esp_rotation_memory_entry_fixtures.h"
#include "fixtures/esp_tail_fixtures.h"

namespace
{
	void number(uint32_t v) { std::printf(" %lu", static_cast<unsigned long>(v)); }
	void start(char kind, const char* set, const char* name) { std::printf("%c %s %s", kind, set, name); }
	void start(char kind, const char* set, size_t index) { std::printf("%c %s %lu", kind, set, static_cast<unsigned long>(index)); }
	void end() { std::putchar('\n'); }

	template <class Word> void words(const Word* w, size_t n)
	{
		for (size_t i = 0; i < n; ++i) { number(w[i].index); number(w[i].value); }
	}

	template <class F> uint32_t mask(const F&) { return 0xffffff; }
	uint32_t mask(const espFirmwareEramTests::Fixture& f) { return f.expectedMask; }

	template <class Fs> void programs(const char* set, const Fs& fixtures)
	{
		for (const auto& f : fixtures)
		{
			start('C', set, f.name);
			number(f.expected); number(mask(f)); number(f.pendingInterpreter);
			for (uint8_t c : f.configuration) number(c);
			words(f.program, f.programSize);
			end();
		}
	}

	template <class Fs> void sequences(const char* set, const Fs& fixtures)
	{
		for (const auto& f : fixtures)
		{
			start('S', set, f.name);
			number(uint32_t(f.count));
			words(f.program, f.count);
			for (size_t i = 0; i < f.actionCount; ++i) { number(f.actions[i].kind); number(f.actions[i].address); number(f.actions[i].value); }
			end();
		}
	}
}

int main()
{
	programs("hardware", espHardwareTests::fixtures);
	programs("config", espConfigTests::fixtures);
	programs("queueConfig", espQueueConfigTests::fixtures);
	programs("pipeline", espPipelineTests::fixtures);
	programs("partialRead", espPartialReadTests::fixtures);
	programs("audit", espAuditTests::fixtures);
	programs("jpOverlap", espJpOverlapTests::fixtures);
	programs("firmwareEram", espFirmwareEramTests::fixtures);

	for (const auto& f : espHostTests::fixtures)
	{
		start('H', "host", f.name);
		number(f.pending); number(0xffffffff); number(6);
		for (unsigned w = 0; w < 6; ++w) { number(f.base + w * 4); number(f.expected[w]); }
		for (size_t i = 0; i < f.count; ++i) { number(f.writes[i].address); number(f.writes[i].value); }
		end();
	}
	for (const auto& f : espQueueHostTests::fixtures)
	{
		start('H', "queueHost", f.name);
		number(0); number(0xffffffff); number(uint32_t(f.wordCount));
		for (size_t i = 0; i < f.wordCount; ++i) { number(f.words[i].address); number(f.words[i].value); }
		for (size_t i = 0; i < f.writeCount; ++i) { number(f.writes[i].address); number(f.writes[i].value); }
		end();
	}
	size_t index = 0;
	for (const auto& f : espBroadcastTests::fixtures)
	{
		const auto write = [](uint32_t address, uint32_t word) { for (unsigned b = 0; b < 4; ++b) { number(address + b); number((word >> (b * 8)) & 0xff); } };
		start('H', "broadcast", index++);
		number(0); number((f.mode & 3) == 3 ? f.selected : 0xffffffff); number(12);
		for (unsigned core = 0; core < 2; ++core) for (unsigned w = 0; w < 6; ++w) { number(core * 0x1000 + (f.pc + w) * 4); number(f.after[core][w]); }
		number(0x2004); number(7); number(0x2003); number(0x54);
		for (unsigned core = 0; core < 2; ++core) for (unsigned w = 0; w < 6; ++w) write(core * 0x1000 + (f.pc + w) * 4, f.before[core][w]);
		number(0x2003); number(f.mode);
		write(f.core * 0x1000 + f.pc * 4, f.payload);
		end();
	}

	for (const auto& f : espConfigTests::irqFixtures)
	{
		start('I', "irq", f.name);
		number(f.expected); number(uint32_t(f.kind));
		for (uint8_t c : f.configuration) number(c);
		words(f.program, f.programSize);
		end();
	}

	for (const auto& f : espRotationMemoryEntryTests::fixtures)
	{
		start('M', "memoryEntry", f.name);
		number(f.before); number(f.expected); number(f.inputWitness);
		words(f.program, f.count);
		end();
	}
	for (const auto& f : espRotationEntryTests::fixtures)
	{
		start('E', "rotationEntry", f.name);
		number(f.before); number(f.after); number(f.config); number(f.config2003); number(f.config2005); number(f.mask);
		end();
	}
	for (const auto& f : espRotationTests::fixtures)
	{
		start('R', "rotation", f.name);
		number(f.config); number(f.patchCount);
		for (uint32_t o : f.observed) number(o);
		for (const auto& patch : f.patches) words(patch, f.patchCount);
		words(f.program, f.count);
		end();
	}
	sequences("inhibit", espInhibitTests::fixtures);
	sequences("tail", espTailTests::fixtures);
}
