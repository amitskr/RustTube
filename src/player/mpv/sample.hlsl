Texture2D<float4> picture : register(t0);
RWTexture2D<float4> sample_image : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint2 size, source_size;
    sample_image.GetDimensions(size.x, size.y);
    picture.GetDimensions(source_size.x, source_size.y);
    if (any(id.xy >= size)) {
        return;
    }
    uint2 source = id.xy * (source_size - 1) / max(size - 1, 1);
    // Store BGRA bytes in an RGBA UAV to keep the CPU analysis format.
    sample_image[id.xy] = picture.Load(int3(source, 0)).bgra;
}
