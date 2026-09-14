// C-01 recon harness: drive PyroWave's Metal port over LunaLux content and
// report encode/decode cost, bitstream size and packet counts.
//
// Evidence, not product. Nothing here is meant to ship; it exists so the
// numbers in the SESSION-NOTES table can be reproduced.
//
// Build: see ../run.sh. Links libpyrowave-metal from a PyroWave checkout.

#import <Metal/Metal.h>
#import <IOSurface/IOSurface.h>
#include <mach/mach_time.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "pyrowave_metal.h"

// The 10-bit patch (10bit-metal-input.patch) adds a fourth CPU buffer format
// and switches the input textures to R16Unorm. Built without it, the harness
// still runs, 8-bit only.
#ifndef PW_HAS_P16
#define PW_HAS_P16 0
#endif

static double g_ns_per_tick;

static void timebase_init(void)
{
	mach_timebase_info_data_t tb;
	mach_timebase_info(&tb);
	g_ns_per_tick = (double)tb.numer / (double)tb.denom;
}

static double ms_since(uint64_t start)
{
	return (double)(mach_absolute_time() - start) * g_ns_per_tick / 1e6;
}

static int cmp_double(const void *a, const void *b)
{
	double x = *(const double *)a, y = *(const double *)b;
	return (x > y) - (x < y);
}

static double median(double *v, int n)
{
	qsort(v, n, sizeof(double), cmp_double);
	return n & 1 ? v[n / 2] : 0.5 * (v[n / 2 - 1] + v[n / 2]);
}

static void *read_all(const char *path, size_t *out_size)
{
	FILE *f = fopen(path, "rb");
	if (!f) { fprintf(stderr, "cannot open %s\n", path); exit(1); }
	fseek(f, 0, SEEK_END);
	long size = ftell(f);
	fseek(f, 0, SEEK_SET);
	void *buf = malloc((size_t)size);
	if (fread(buf, 1, (size_t)size, f) != (size_t)size) { fprintf(stderr, "short read %s\n", path); exit(1); }
	fclose(f);
	*out_size = (size_t)size;
	return buf;
}

typedef struct
{
	int width, height;            // luma extent
	int chroma_width, chroma_height;
	int bytes_per_sample;         // 1 or 2
	pyrowave_chroma_subsampling chroma;
	uint8_t *plane[3];
	size_t plane_bytes[3];
	size_t stride[3];
} Frame;

static void frame_from_file(Frame *fr, const char *path, int width, int height,
                            int is444, int depth)
{
	size_t size = 0;
	uint8_t *data = read_all(path, &size);

	fr->width = width;
	fr->height = height;
	fr->bytes_per_sample = depth > 8 ? 2 : 1;
	fr->chroma = is444 ? PYROWAVE_CHROMA_SUBSAMPLING_444 : PYROWAVE_CHROMA_SUBSAMPLING_420;
	fr->chroma_width = is444 ? width : width / 2;
	fr->chroma_height = is444 ? height : height / 2;

	size_t luma = (size_t)width * height * fr->bytes_per_sample;
	size_t chroma = (size_t)fr->chroma_width * fr->chroma_height * fr->bytes_per_sample;
	if (size != luma + 2 * chroma)
	{
		fprintf(stderr, "%s: %zu bytes, expected %zu for %dx%d %s %d-bit\n",
		        path, size, luma + 2 * chroma, width, height, is444 ? "444" : "420", depth);
		exit(1);
	}

	fr->plane[0] = data;
	fr->plane[1] = data + luma;
	fr->plane[2] = data + luma + chroma;
	fr->plane_bytes[0] = luma;
	fr->plane_bytes[1] = fr->plane_bytes[2] = chroma;
	fr->stride[0] = (size_t)width * fr->bytes_per_sample;
	fr->stride[1] = fr->stride[2] = (size_t)fr->chroma_width * fr->bytes_per_sample;

	// R16Unorm normalizes over the full 16-bit range, so 10-bit codes are
	// scaled up rather than left right-justified -- otherwise the encoder
	// would see a picture at 1/64 amplitude. Bit replication keeps 1023
	// mapping to 65535, and the inverse (>> 6) is exact.
	if (fr->bytes_per_sample == 2)
	{
		uint16_t *s16 = (uint16_t *)data;
		for (size_t i = 0; i < size / 2; i++)
			s16[i] = (uint16_t)((s16[i] << 6) | (s16[i] >> 4));
	}
}

// Undo the 10-to-16 scaling above, in place, before a decoded plane is
// written out in the same 10-bit-code form the source files use.
static void unscale16(uint8_t *buf, size_t bytes)
{
	uint16_t *s16 = (uint16_t *)buf;
	for (size_t i = 0; i < bytes / 2; i++)
		s16[i] >>= 6;
}

// Three single plane IOSurfaces, the layout the Metal port's GPU entry point
// takes. This is the shape a real sender would hand it: no staging copy.
static IOSurfaceRef make_plane_surface(int width, int height, int bytes_per_sample)
{
	uint32_t fourcc = bytes_per_sample == 2 ? 'L016' : 'L008';
	size_t stride = IOSurfaceAlignProperty(kIOSurfaceBytesPerRow,
	                                       (size_t)width * bytes_per_sample);
	NSDictionary *props = @{
		(id)kIOSurfaceWidth: @(width),
		(id)kIOSurfaceHeight: @(height),
		(id)kIOSurfaceBytesPerElement: @(bytes_per_sample),
		(id)kIOSurfaceBytesPerRow: @(stride),
		(id)kIOSurfaceAllocSize: @(stride * height),
		(id)kIOSurfacePixelFormat: @(fourcc),
	};
	IOSurfaceRef s = IOSurfaceCreate((__bridge CFDictionaryRef)props);
	if (!s) { fprintf(stderr, "IOSurfaceCreate failed\n"); exit(1); }
	return s;
}

static void surface_upload(IOSurfaceRef s, const uint8_t *src, size_t src_stride, int height)
{
	IOSurfaceLock(s, 0, NULL);
	uint8_t *dst = IOSurfaceGetBaseAddress(s);
	size_t dst_stride = IOSurfaceGetBytesPerRow(s);
	for (int y = 0; y < height; y++)
		memcpy(dst + (size_t)y * dst_stride, src + (size_t)y * src_stride, src_stride);
	IOSurfaceUnlock(s, 0, NULL);
}

static void die_pw(const char *what, pyrowave_result r)
{
	fprintf(stderr, "%s: %s (%d)\n", what, pyrowave_result_to_string(r), r);
	exit(1);
}

int main(int argc, char **argv)
{
	const char *input = NULL, *out_planes = NULL, *label = "content";
	int width = 1920, height = 1080, is444 = 1, depth = 8, frames = 120;
	int use_gpu_path = 1;
	size_t target = 0;
	size_t boundary_a = 1200, boundary_b = 8000;
	int header_only = 0;

	for (int i = 1; i < argc; i++)
	{
		if (!strcmp(argv[i], "--input")) input = argv[++i];
		else if (!strcmp(argv[i], "--label")) label = argv[++i];
		else if (!strcmp(argv[i], "--width")) width = atoi(argv[++i]);
		else if (!strcmp(argv[i], "--height")) height = atoi(argv[++i]);
		else if (!strcmp(argv[i], "--chroma")) is444 = !strcmp(argv[++i], "444");
		else if (!strcmp(argv[i], "--depth")) depth = atoi(argv[++i]);
		else if (!strcmp(argv[i], "--target")) target = (size_t)atol(argv[++i]);
		else if (!strcmp(argv[i], "--frames")) frames = atoi(argv[++i]);
		else if (!strcmp(argv[i], "--out-planes")) out_planes = argv[++i];
		else if (!strcmp(argv[i], "--encode-path")) use_gpu_path = !strcmp(argv[++i], "gpu");
		else if (!strcmp(argv[i], "--boundary-a")) boundary_a = (size_t)atol(argv[++i]);
		else if (!strcmp(argv[i], "--boundary-b")) boundary_b = (size_t)atol(argv[++i]);
		else if (!strcmp(argv[i], "--csv-header")) header_only = 1;
		else { fprintf(stderr, "unknown flag %s\n", argv[i]); return 1; }
	}

	if (header_only)
	{
		printf("label,chroma,depth,encode_path,target_bytes,frames,"
		       "encode_ms_med,encode_ms_min,decode_ms_med,decode_ms_min,readback_ms_med,"
		       "bitstream_bytes,bpp,mbps_at_60,packets_b_a,packets_b_b,"
	       "max_packet_bytes,oversized_packets\n");
		return 0;
	}
	if (!input) { fprintf(stderr, "--input is required\n"); return 1; }
	if (depth > 8 && !PW_HAS_P16)
	{
		fprintf(stderr, "this build has no 10-bit input support; apply 10bit-metal-input.patch\n");
		return 1;
	}

	timebase_init();

	Frame fr;
	frame_from_file(&fr, input, width, height, is444, depth);

	@autoreleasepool {
	id<MTLDevice> mtl = MTLCreateSystemDefaultDevice();
	if (!pyrowave_device_is_supported((__bridge void *)mtl))
	{
		fprintf(stderr, "device %s is not supported by PyroWave\n", mtl.name.UTF8String);
		return 1;
	}

	pyrowave_device dev = NULL;
	pyrowave_device_create_info dci = { .mtl_device = (__bridge void *)mtl };
	pyrowave_result r = pyrowave_device_create(&dci, &dev);
	if (r != PYROWAVE_SUCCESS) die_pw("pyrowave_device_create", r);

	pyrowave_encoder enc = NULL;
	pyrowave_encoder_create_info eci = {
		.device = dev, .width = width, .height = height, .chroma = fr.chroma
	};
	r = pyrowave_encoder_create(&eci, &enc);
	if (r != PYROWAVE_SUCCESS) die_pw("pyrowave_encoder_create", r);

	pyrowave_decoder dec = NULL;
	pyrowave_decoder_create_info dcinfo = {
		.device = dev, .width = width, .height = height, .chroma = fr.chroma
	};
	r = pyrowave_decoder_create(&dcinfo, &dec);
	if (r != PYROWAVE_SUCCESS) die_pw("pyrowave_decoder_create", r);

	// Uncompressed size of this frame in the codec's own sampling, used only
	// to sanity check the rate control target.
	size_t uncompressed = fr.plane_bytes[0] + fr.plane_bytes[1] + fr.plane_bytes[2];
	if (target == 0) target = uncompressed / 10;

	// --- input staging -------------------------------------------------
	IOSurfaceRef surf[3] = { NULL, NULL, NULL };
	pyrowave_gpu_input gpu_input = { { NULL, NULL, NULL } };
	pyrowave_cpu_buffer cpu_input = {};

	if (use_gpu_path)
	{
		int w[3] = { fr.width, fr.chroma_width, fr.chroma_width };
		int h[3] = { fr.height, fr.chroma_height, fr.chroma_height };
		for (int i = 0; i < 3; i++)
		{
			surf[i] = make_plane_surface(w[i], h[i], fr.bytes_per_sample);
			surface_upload(surf[i], fr.plane[i], fr.stride[i], h[i]);
			gpu_input.planes[i] = surf[i];
		}
	}
	else
	{
		for (int i = 0; i < 3; i++)
		{
			cpu_input.data[i] = fr.plane[i];
			cpu_input.row_stride_in_bytes[i] = fr.stride[i];
			cpu_input.plane_size_in_bytes[i] = fr.plane_bytes[i];
		}
		cpu_input.width = width;
		cpu_input.height = height;
#if PW_HAS_P16
		if (depth > 8)
			cpu_input.format = is444 ? PYROWAVE_CPU_BUFFER_FORMAT_YUV444P16
			                         : PYROWAVE_CPU_BUFFER_FORMAT_YUV420P16;
		else
#endif
			cpu_input.format = is444 ? PYROWAVE_CPU_BUFFER_FORMAT_YUV444P
			                         : PYROWAVE_CPU_BUFFER_FORMAT_YUV420P;
	}

	// --- decode targets -------------------------------------------------
	id<MTLCommandQueue> queue = [mtl newCommandQueue];
	id<MTLTexture> out_tex[3];
	MTLPixelFormat out_fmt = depth > 8 ? MTLPixelFormatR16Unorm : MTLPixelFormatR8Unorm;
	{
		int w[3] = { fr.width, fr.chroma_width, fr.chroma_width };
		int h[3] = { fr.height, fr.chroma_height, fr.chroma_height };
		for (int i = 0; i < 3; i++)
		{
			MTLTextureDescriptor *d = [MTLTextureDescriptor new];
			d.textureType = MTLTextureType2D;
			d.pixelFormat = out_fmt;
			d.width = (NSUInteger)w[i];
			d.height = (NSUInteger)h[i];
			d.usage = MTLTextureUsageShaderWrite | MTLTextureUsageShaderRead;
			d.storageMode = MTLStorageModeShared;
			out_tex[i] = [mtl newTextureWithDescriptor:d];
		}
	}
	pyrowave_gpu_buffers out_buffers = {
		{ (__bridge void *)out_tex[0], (__bridge void *)out_tex[1], (__bridge void *)out_tex[2] }
	};

	size_t bitstream_capacity = target * 4 + (1u << 20);
	void *bitstream = malloc(bitstream_capacity);
	pyrowave_rate_control rc = { .maximum_bitstream_size = target };

	// Packet array sized generously; compute_num_packets reports the real count.
	size_t max_packets = 0;
	double *enc_ms = calloc((size_t)frames, sizeof(double));
	double *dec_ms = calloc((size_t)frames, sizeof(double));
	double *rb_ms = calloc((size_t)frames, sizeof(double));

	size_t last_bitstream_bytes = 0, packets_a = 0, packets_b = 0;
	size_t max_packet_bytes = 0, oversized_packets = 0;

	for (int f = 0; f < frames; f++)
	{
		// ---- encode ----
		uint64_t t0 = mach_absolute_time();
		if (use_gpu_path)
			r = pyrowave_encoder_encode_gpu_synchronous(enc, &gpu_input, &rc);
		else
			r = pyrowave_encoder_encode_cpu_synchronous(enc, &cpu_input, &rc);
		if (r != PYROWAVE_SUCCESS) die_pw("encode", r);

		// The query is what blocks on the GPU, so it belongs inside the
		// encode timing: a sender cannot packetize before it returns.
		size_t n_a = 0;
		r = pyrowave_encoder_compute_num_packets(enc, boundary_a, &n_a);
		if (r != PYROWAVE_SUCCESS) die_pw("compute_num_packets", r);
		enc_ms[f] = ms_since(t0);

		size_t n_b = 0;
		r = pyrowave_encoder_compute_num_packets(enc, boundary_b, &n_b);
		if (r != PYROWAVE_SUCCESS) die_pw("compute_num_packets(b)", r);
		packets_a = n_a;
		packets_b = n_b;

		if (n_a > max_packets)
		{
			max_packets = n_a + 64;
		}
		static pyrowave_packet *packets = NULL;
		static size_t packets_cap = 0;
		if (packets_cap < max_packets)
		{
			packets = realloc(packets, max_packets * sizeof(pyrowave_packet));
			packets_cap = max_packets;
		}

		size_t out_packets = 0;
		r = pyrowave_encoder_packetize(enc, packets, boundary_a, &out_packets,
		                               bitstream, bitstream_capacity);
		if (r != PYROWAVE_SUCCESS) die_pw("packetize", r);

		size_t total = 0;
		for (size_t p = 0; p < out_packets; p++)
		{
			total += packets[p].size;
			// The boundary is a request, not a cap: a coded 32x32 block that is
			// on its own larger than it comes back as one oversized packet. A
			// sender sizing datagrams to an MTU has to know how often that
			// happens, so the harness reports the worst one it ever saw.
			if (packets[p].size > max_packet_bytes)
				max_packet_bytes = packets[p].size;
			if (packets[p].size > boundary_a)
				oversized_packets++;
		}
		last_bitstream_bytes = total;

		// ---- decode ----
		pyrowave_decoder_clear(dec);
		for (size_t p = 0; p < out_packets; p++)
		{
			r = pyrowave_decoder_push_packet(dec, (const uint8_t *)bitstream + packets[p].offset,
			                                 packets[p].size);
			if (r != PYROWAVE_SUCCESS) die_pw("push_packet", r);
		}
		if (!pyrowave_decoder_decode_is_ready(dec, false))
		{
			fprintf(stderr, "decoder says the frame is incomplete after every packet\n");
			return 1;
		}

		uint64_t t1 = mach_absolute_time();
		id<MTLCommandBuffer> cb = [queue commandBuffer];
		r = pyrowave_decoder_decode_gpu_buffer(dec, (__bridge void *)cb, &out_buffers);
		if (r != PYROWAVE_SUCCESS) die_pw("decode", r);
		[cb commit];
		[cb waitUntilCompleted];
		dec_ms[f] = ms_since(t1);

		if (f == frames - 1 && out_planes)
		{
			uint64_t t2 = mach_absolute_time();
			FILE *o = fopen(out_planes, "wb");
			if (!o) { fprintf(stderr, "cannot write %s\n", out_planes); return 1; }
			int w[3] = { fr.width, fr.chroma_width, fr.chroma_width };
			int h[3] = { fr.height, fr.chroma_height, fr.chroma_height };
			for (int i = 0; i < 3; i++)
			{
				size_t stride = (size_t)w[i] * fr.bytes_per_sample;
				uint8_t *buf = malloc(stride * (size_t)h[i]);
				[out_tex[i] getBytes:buf
				         bytesPerRow:stride
				          fromRegion:MTLRegionMake2D(0, 0, (NSUInteger)w[i], (NSUInteger)h[i])
				         mipmapLevel:0];
				if (fr.bytes_per_sample == 2)
					unscale16(buf, stride * (size_t)h[i]);
				fwrite(buf, 1, stride * (size_t)h[i], o);
				free(buf);
			}
			fclose(o);
			rb_ms[f] = ms_since(t2);
		}
		else
		{
			// Readback of luma only, to price the "get it back to the CPU" step
			// without writing a file every frame.
			uint64_t t2 = mach_absolute_time();
			static uint8_t *scratch = NULL;
			size_t stride = (size_t)fr.width * fr.bytes_per_sample;
			if (!scratch) scratch = malloc(stride * (size_t)fr.height);
			[out_tex[0] getBytes:scratch
			         bytesPerRow:stride
			          fromRegion:MTLRegionMake2D(0, 0, (NSUInteger)fr.width, (NSUInteger)fr.height)
			         mipmapLevel:0];
			rb_ms[f] = ms_since(t2);
		}
	}

	// Discard the first 10% as warm-up: the first frames pay pipeline warm-up
	// and page faults that a steady sender never sees again.
	int skip = frames / 10;
	int n = frames - skip;
	double e_med = median(enc_ms + skip, n);
	double e_min = enc_ms[skip];   // median() sorted in place; min is now first
	double d_med = median(dec_ms + skip, n);
	double d_min = dec_ms[skip];
	double rbm = median(rb_ms + skip, n);

	double bpp = 8.0 * (double)last_bitstream_bytes / ((double)width * height);
	double mbps60 = (double)last_bitstream_bytes * 8.0 * 60.0 / 1e6;

	printf("%s,%s,%d,%s,%zu,%d,%.4f,%.4f,%.4f,%.4f,%.4f,%zu,%.4f,%.2f,%zu,%zu,%zu,%zu\n",
	       label, is444 ? "444" : "420", depth, use_gpu_path ? "gpu" : "cpu",
	       target, frames, e_med, e_min, d_med, d_min, rbm,
	       last_bitstream_bytes, bpp, mbps60, packets_a, packets_b,
	       max_packet_bytes, oversized_packets);

	pyrowave_decoder_destroy(dec);
	pyrowave_encoder_destroy(enc);
	pyrowave_device_destroy(dev);
	for (int i = 0; i < 3; i++) if (surf[i]) CFRelease(surf[i]);
	}
	return 0;
}
