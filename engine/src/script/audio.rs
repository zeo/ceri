// web audio over the engine mixer: contexts, gain and buffer source nodes, and buffers decoded
// off the script thread

use std::collections::{BTreeMap, btree_map::Entry};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::operations::is_primitive;
use super::realm::{Builder, Native};
use super::typed::ElementKind;
use super::*;
use crate::audio::{
    AnalyserTap, AudioDevice, AudioOutput, AudioRender, BiquadFilter, BiquadFilterType,
    BiquadParams, Clock, ConvolverNode, DynamicsCompressorNode, DynamicsCompressorParams,
    StereoPannerNode, WaveShaperNode, WaveShaperOversample, decode,
};
use crate::bridge::Waker;
use crate::web_audio::{
    self, Automation, Block, CountMode, DelayLine, Dsp, Edge, Graph, Heard, Iir, Mixing,
    Oscillator, Param, Player, Processor, Quantum, Schedule, ScriptBlock, ScriptTap, SharedUnit,
    Sink, Space, Unit, Values, Wave, lock,
};

const MAX_CHANNELS: u32 = 32;
// 1 GiB of samples, an hour and a half of stereo sound
const MAX_BUFFER_SAMPLES: u64 = 1 << 28;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioClass {
    BaseContext,
    Context,
    Node,
    Destination,
    Gain,
    ScheduledSource,
    BufferSource,
    BiquadFilter,
    DynamicsCompressor,
    Delay,
    StereoPanner,
    Panner,
    Listener,
    Analyser,
    Convolver,
    WaveShaper,
    MediaStreamDestination,
    MediaElementSource,
    MediaStreamSource,
    ScriptProcessor,
    SinkInfo,
    Worklet,
    WorkletNode,
    WorkletPort,
    Param,
    ParamMap,
    Buffer,
    OfflineContext,
    Oscillator,
    ConstantSource,
    IirFilter,
    ChannelSplitter,
    ChannelMerger,
    PeriodicWave,
}

// in order, so a parent's prototype exists before its children
const INTERFACES: &[(AudioClass, &str, Option<AudioClass>, u32)] = &[
    (AudioClass::BaseContext, "BaseAudioContext", None, 0),
    (
        AudioClass::Context,
        "AudioContext",
        Some(AudioClass::BaseContext),
        0,
    ),
    (AudioClass::Node, "AudioNode", None, 0),
    (
        AudioClass::Destination,
        "AudioDestinationNode",
        Some(AudioClass::Node),
        0,
    ),
    (AudioClass::Gain, "GainNode", Some(AudioClass::Node), 1),
    (
        AudioClass::ScheduledSource,
        "AudioScheduledSourceNode",
        Some(AudioClass::Node),
        0,
    ),
    (
        AudioClass::BufferSource,
        "AudioBufferSourceNode",
        Some(AudioClass::ScheduledSource),
        1,
    ),
    (
        AudioClass::BiquadFilter,
        "BiquadFilterNode",
        Some(AudioClass::Node),
        1,
    ),
    (
        AudioClass::DynamicsCompressor,
        "DynamicsCompressorNode",
        Some(AudioClass::Node),
        1,
    ),
    (AudioClass::Delay, "DelayNode", Some(AudioClass::Node), 1),
    (
        AudioClass::StereoPanner,
        "StereoPannerNode",
        Some(AudioClass::Node),
        1,
    ),
    (
        AudioClass::Analyser,
        "AnalyserNode",
        Some(AudioClass::Node),
        1,
    ),
    (
        AudioClass::Convolver,
        "ConvolverNode",
        Some(AudioClass::Node),
        1,
    ),
    (
        AudioClass::WaveShaper,
        "WaveShaperNode",
        Some(AudioClass::Node),
        1,
    ),
    (
        AudioClass::MediaStreamDestination,
        "MediaStreamAudioDestinationNode",
        Some(AudioClass::Node),
        1,
    ),
    (
        AudioClass::MediaElementSource,
        "MediaElementAudioSourceNode",
        Some(AudioClass::Node),
        2,
    ),
    (
        AudioClass::MediaStreamSource,
        "MediaStreamAudioSourceNode",
        Some(AudioClass::Node),
        2,
    ),
    (
        AudioClass::ScriptProcessor,
        "ScriptProcessorNode",
        Some(AudioClass::Node),
        0,
    ),
    (AudioClass::SinkInfo, "AudioSinkInfo", None, 0),
    (AudioClass::Worklet, "AudioWorklet", None, 0),
    (
        AudioClass::WorkletNode,
        "AudioWorkletNode",
        Some(AudioClass::Node),
        2,
    ),
    (AudioClass::Param, "AudioParam", None, 0),
    (AudioClass::ParamMap, "AudioParamMap", None, 0),
    (AudioClass::Buffer, "AudioBuffer", None, 1),
    (AudioClass::Listener, "AudioListener", None, 0),
    (AudioClass::Panner, "PannerNode", Some(AudioClass::Node), 1),
    (
        AudioClass::OfflineContext,
        "OfflineAudioContext",
        Some(AudioClass::BaseContext),
        1,
    ),
    (
        AudioClass::Oscillator,
        "OscillatorNode",
        Some(AudioClass::ScheduledSource),
        1,
    ),
    (
        AudioClass::ConstantSource,
        "ConstantSourceNode",
        Some(AudioClass::ScheduledSource),
        1,
    ),
    (
        AudioClass::IirFilter,
        "IIRFilterNode",
        Some(AudioClass::Node),
        2,
    ),
    (
        AudioClass::ChannelSplitter,
        "ChannelSplitterNode",
        Some(AudioClass::Node),
        1,
    ),
    (
        AudioClass::ChannelMerger,
        "ChannelMergerNode",
        Some(AudioClass::Node),
        1,
    ),
    (AudioClass::PeriodicWave, "PeriodicWave", None, 1),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioMember {
    SampleRate,
    CurrentTime,
    State,
    Destination,
    Listener,
    AudioWorklet,
    CreateGain,
    CreateBufferSource,
    CreateBiquadFilter,
    CreateDynamicsCompressor,
    CreateDelay,
    CreateStereoPanner,
    CreatePanner,
    CreateAnalyser,
    CreateConvolver,
    CreateWaveShaper,
    CreateMediaStreamDestination,
    CreateMediaElementSource,
    CreateMediaStreamSource,
    CreateScriptProcessor,
    ScriptBufferSize,
    RenderQuantumSize,
    BaseLatency,
    OutputLatency,
    OutputTimestamp,
    SinkId,
    SetSinkId,
    SinkType,
    CreateBuffer,
    DecodeAudioData,
    Resume,
    Suspend,
    Close,
    Connect,
    Disconnect,
    Context,
    NumberOfInputs,
    NumberOfOutputs,
    ChannelCount,
    MaxChannelCount,
    Start,
    Stop,
    Buffer,
    SetBuffer,
    Loop,
    SetLoop,
    LoopStart,
    SetLoopStart,
    LoopEnd,
    SetLoopEnd,
    BiquadType,
    SetBiquadType,
    BiquadGetFrequencyResponse,
    CompressorReduction,
    AnalyserFftSize,
    SetAnalyserFftSize,
    AnalyserFrequencyBinCount,
    AnalyserMinDecibels,
    SetAnalyserMinDecibels,
    AnalyserMaxDecibels,
    SetAnalyserMaxDecibels,
    AnalyserSmoothing,
    SetAnalyserSmoothing,
    AnalyserGetFloatFrequencyData,
    AnalyserGetByteFrequencyData,
    AnalyserGetFloatTimeDomainData,
    AnalyserGetByteTimeDomainData,
    ConvolverBuffer,
    SetConvolverBuffer,
    ConvolverNormalize,
    SetConvolverNormalize,
    WaveShaperCurve,
    SetWaveShaperCurve,
    WaveShaperOversample,
    SetWaveShaperOversample,
    MediaStreamDestStream,
    MediaElement,
    MediaStream,
    WorkletAddModule,
    WorkletParameters,
    WorkletPort,
    WorkletPortPostMessage,
    WorkletPortStart,
    WorkletPortClose,
    ListenerSetPosition,
    ListenerSetOrientation,
    SpatialPanningModel,
    SetSpatialPanningModel,
    SpatialDistanceModel,
    SetSpatialDistanceModel,
    SpatialRefDistance,
    SetSpatialRefDistance,
    SpatialMaxDistance,
    SetSpatialMaxDistance,
    SpatialRolloffFactor,
    SetSpatialRolloffFactor,
    SpatialConeInnerAngle,
    SetSpatialConeInnerAngle,
    SpatialConeOuterAngle,
    SetSpatialConeOuterAngle,
    SpatialConeOuterGain,
    SetSpatialConeOuterGain,
    SpatialSetPosition,
    SpatialSetOrientation,
    ParamValue,
    SetParamValue,
    DefaultValue,
    MinValue,
    MaxValue,
    ParamSetValueAtTime,
    ParamLinearRampToValueAtTime,
    ParamExponentialRampToValueAtTime,
    ParamSetTargetAtTime,
    ParamCancelScheduledValues,
    ParamMapSize,
    ParamMapGet,
    ParamMapHas,
    ParamMapKeys,
    ParamMapValues,
    ParamMapEntries,
    ParamMapForEach,
    BufferRate,
    Length,
    Duration,
    NumberOfChannels,
    GetChannelData,
    CopyFromChannel,
    CopyToChannel,
    // a node's or the listener's param, by its place there
    NodeParam(AudioClass, u8),
    CreateOscillator,
    CreateConstantSource,
    CreateIirFilter,
    CreateChannelSplitter,
    CreateChannelMerger,
    CreatePeriodicWave,
    StartRendering,
    SuspendOffline,
    ResumeOffline,
    OfflineLength,
    SetChannelCount,
    ChannelCountMode,
    SetChannelCountMode,
    ChannelInterpretation,
    SetChannelInterpretation,
    OscillatorType,
    SetOscillatorType,
    SetPeriodicWave,
    IirGetFrequencyResponse,
    ParamSetValueCurveAtTime,
    ParamCancelAndHoldAtTime,
    ParamAutomationRate,
    SetParamAutomationRate,
}

#[derive(Clone, Copy)]
enum Member {
    Method(u32),
    Accessor(Option<AudioMember>),
}

const MEMBERS: &[(AudioClass, &str, AudioMember, Member)] = {
    use AudioClass as C;
    use AudioMember as M;
    use Member::{Accessor, Method};
    &[
        (C::BaseContext, "sampleRate", M::SampleRate, Accessor(None)),
        (
            C::BaseContext,
            "currentTime",
            M::CurrentTime,
            Accessor(None),
        ),
        (C::BaseContext, "state", M::State, Accessor(None)),
        (
            C::BaseContext,
            "destination",
            M::Destination,
            Accessor(None),
        ),
        (C::BaseContext, "listener", M::Listener, Accessor(None)),
        (
            C::BaseContext,
            "audioWorklet",
            M::AudioWorklet,
            Accessor(None),
        ),
        (C::BaseContext, "createGain", M::CreateGain, Method(0)),
        (
            C::BaseContext,
            "createBufferSource",
            M::CreateBufferSource,
            Method(0),
        ),
        (
            C::BaseContext,
            "createBiquadFilter",
            M::CreateBiquadFilter,
            Method(0),
        ),
        (
            C::BaseContext,
            "createDynamicsCompressor",
            M::CreateDynamicsCompressor,
            Method(0),
        ),
        (C::BaseContext, "createDelay", M::CreateDelay, Method(0)),
        (
            C::BaseContext,
            "createStereoPanner",
            M::CreateStereoPanner,
            Method(0),
        ),
        (C::BaseContext, "createPanner", M::CreatePanner, Method(0)),
        (
            C::BaseContext,
            "createAnalyser",
            M::CreateAnalyser,
            Method(0),
        ),
        (
            C::BaseContext,
            "createConvolver",
            M::CreateConvolver,
            Method(0),
        ),
        (
            C::BaseContext,
            "createWaveShaper",
            M::CreateWaveShaper,
            Method(0),
        ),
        (
            C::Context,
            "createMediaStreamDestination",
            M::CreateMediaStreamDestination,
            Method(0),
        ),
        (
            C::Context,
            "createMediaElementSource",
            M::CreateMediaElementSource,
            Method(1),
        ),
        (
            C::Context,
            "createMediaStreamSource",
            M::CreateMediaStreamSource,
            Method(1),
        ),
        (C::BaseContext, "createBuffer", M::CreateBuffer, Method(3)),
        (
            C::BaseContext,
            "decodeAudioData",
            M::DecodeAudioData,
            Method(1),
        ),
        (C::Context, "resume", M::Resume, Method(0)),
        (C::Context, "suspend", M::Suspend, Method(0)),
        (C::Context, "close", M::Close, Method(0)),
        (C::Context, "baseLatency", M::BaseLatency, Accessor(None)),
        (
            C::Context,
            "outputLatency",
            M::OutputLatency,
            Accessor(None),
        ),
        (
            C::Context,
            "getOutputTimestamp",
            M::OutputTimestamp,
            Method(0),
        ),
        (C::Context, "sinkId", M::SinkId, Accessor(None)),
        (C::Context, "setSinkId", M::SetSinkId, Method(1)),
        (C::SinkInfo, "type", M::SinkType, Accessor(None)),
        (
            C::BaseContext,
            "renderQuantumSize",
            M::RenderQuantumSize,
            Accessor(None),
        ),
        (
            C::BaseContext,
            "createScriptProcessor",
            M::CreateScriptProcessor,
            Method(0),
        ),
        (
            C::ScriptProcessor,
            "bufferSize",
            M::ScriptBufferSize,
            Accessor(None),
        ),
        (C::Node, "connect", M::Connect, Method(1)),
        (C::Node, "disconnect", M::Disconnect, Method(0)),
        (C::Node, "context", M::Context, Accessor(None)),
        (C::Node, "numberOfInputs", M::NumberOfInputs, Accessor(None)),
        (
            C::Node,
            "numberOfOutputs",
            M::NumberOfOutputs,
            Accessor(None),
        ),
        (
            C::Node,
            "channelCount",
            M::ChannelCount,
            Accessor(Some(M::SetChannelCount)),
        ),
        (
            C::Node,
            "channelCountMode",
            M::ChannelCountMode,
            Accessor(Some(M::SetChannelCountMode)),
        ),
        (
            C::Node,
            "channelInterpretation",
            M::ChannelInterpretation,
            Accessor(Some(M::SetChannelInterpretation)),
        ),
        (
            C::Destination,
            "maxChannelCount",
            M::MaxChannelCount,
            Accessor(None),
        ),
        (C::Gain, "gain", M::NodeParam(C::Gain, 0), Accessor(None)),
        (C::ScheduledSource, "start", M::Start, Method(0)),
        (C::ScheduledSource, "stop", M::Stop, Method(0)),
        (
            C::BufferSource,
            "buffer",
            M::Buffer,
            Accessor(Some(M::SetBuffer)),
        ),
        (
            C::BufferSource,
            "playbackRate",
            M::NodeParam(C::BufferSource, 0),
            Accessor(None),
        ),
        (
            C::BufferSource,
            "detune",
            M::NodeParam(C::BufferSource, 1),
            Accessor(None),
        ),
        (C::BufferSource, "loop", M::Loop, Accessor(Some(M::SetLoop))),
        (
            C::BufferSource,
            "loopStart",
            M::LoopStart,
            Accessor(Some(M::SetLoopStart)),
        ),
        (
            C::BufferSource,
            "loopEnd",
            M::LoopEnd,
            Accessor(Some(M::SetLoopEnd)),
        ),
        (
            C::BiquadFilter,
            "type",
            M::BiquadType,
            Accessor(Some(M::SetBiquadType)),
        ),
        (
            C::BiquadFilter,
            "frequency",
            M::NodeParam(C::BiquadFilter, 0),
            Accessor(None),
        ),
        (
            C::BiquadFilter,
            "detune",
            M::NodeParam(C::BiquadFilter, 1),
            Accessor(None),
        ),
        (
            C::BiquadFilter,
            "Q",
            M::NodeParam(C::BiquadFilter, 2),
            Accessor(None),
        ),
        (
            C::BiquadFilter,
            "gain",
            M::NodeParam(C::BiquadFilter, 3),
            Accessor(None),
        ),
        (
            C::BiquadFilter,
            "getFrequencyResponse",
            M::BiquadGetFrequencyResponse,
            Method(3),
        ),
        (
            C::DynamicsCompressor,
            "threshold",
            M::NodeParam(C::DynamicsCompressor, 0),
            Accessor(None),
        ),
        (
            C::DynamicsCompressor,
            "knee",
            M::NodeParam(C::DynamicsCompressor, 1),
            Accessor(None),
        ),
        (
            C::DynamicsCompressor,
            "ratio",
            M::NodeParam(C::DynamicsCompressor, 2),
            Accessor(None),
        ),
        (
            C::DynamicsCompressor,
            "attack",
            M::NodeParam(C::DynamicsCompressor, 3),
            Accessor(None),
        ),
        (
            C::DynamicsCompressor,
            "release",
            M::NodeParam(C::DynamicsCompressor, 4),
            Accessor(None),
        ),
        (
            C::DynamicsCompressor,
            "reduction",
            M::CompressorReduction,
            Accessor(None),
        ),
        (
            C::Delay,
            "delayTime",
            M::NodeParam(C::Delay, 0),
            Accessor(None),
        ),
        (
            C::StereoPanner,
            "pan",
            M::NodeParam(C::StereoPanner, 0),
            Accessor(None),
        ),
        (
            C::Analyser,
            "fftSize",
            M::AnalyserFftSize,
            Accessor(Some(M::SetAnalyserFftSize)),
        ),
        (
            C::Analyser,
            "frequencyBinCount",
            M::AnalyserFrequencyBinCount,
            Accessor(None),
        ),
        (
            C::Analyser,
            "minDecibels",
            M::AnalyserMinDecibels,
            Accessor(Some(M::SetAnalyserMinDecibels)),
        ),
        (
            C::Analyser,
            "maxDecibels",
            M::AnalyserMaxDecibels,
            Accessor(Some(M::SetAnalyserMaxDecibels)),
        ),
        (
            C::Analyser,
            "smoothingTimeConstant",
            M::AnalyserSmoothing,
            Accessor(Some(M::SetAnalyserSmoothing)),
        ),
        (
            C::Analyser,
            "getFloatFrequencyData",
            M::AnalyserGetFloatFrequencyData,
            Method(1),
        ),
        (
            C::Analyser,
            "getByteFrequencyData",
            M::AnalyserGetByteFrequencyData,
            Method(1),
        ),
        (
            C::Analyser,
            "getFloatTimeDomainData",
            M::AnalyserGetFloatTimeDomainData,
            Method(1),
        ),
        (
            C::Analyser,
            "getByteTimeDomainData",
            M::AnalyserGetByteTimeDomainData,
            Method(1),
        ),
        (C::Worklet, "addModule", M::WorkletAddModule, Method(1)),
        (
            C::WorkletNode,
            "parameters",
            M::WorkletParameters,
            Accessor(None),
        ),
        (C::WorkletNode, "port", M::WorkletPort, Accessor(None)),
        (
            C::WorkletPort,
            "postMessage",
            M::WorkletPortPostMessage,
            Method(1),
        ),
        (C::WorkletPort, "start", M::WorkletPortStart, Method(0)),
        (C::WorkletPort, "close", M::WorkletPortClose, Method(0)),
        (
            C::Param,
            "value",
            M::ParamValue,
            Accessor(Some(M::SetParamValue)),
        ),
        (C::Param, "defaultValue", M::DefaultValue, Accessor(None)),
        (C::Param, "minValue", M::MinValue, Accessor(None)),
        (C::Param, "maxValue", M::MaxValue, Accessor(None)),
        (
            C::Param,
            "setValueAtTime",
            M::ParamSetValueAtTime,
            Method(2),
        ),
        (
            C::Param,
            "linearRampToValueAtTime",
            M::ParamLinearRampToValueAtTime,
            Method(2),
        ),
        (
            C::Param,
            "exponentialRampToValueAtTime",
            M::ParamExponentialRampToValueAtTime,
            Method(2),
        ),
        (
            C::Param,
            "setTargetAtTime",
            M::ParamSetTargetAtTime,
            Method(3),
        ),
        (
            C::Param,
            "cancelScheduledValues",
            M::ParamCancelScheduledValues,
            Method(1),
        ),
        (C::ParamMap, "size", M::ParamMapSize, Accessor(None)),
        (C::ParamMap, "get", M::ParamMapGet, Method(1)),
        (C::ParamMap, "has", M::ParamMapHas, Method(1)),
        (C::ParamMap, "keys", M::ParamMapKeys, Method(0)),
        (C::ParamMap, "values", M::ParamMapValues, Method(0)),
        (C::ParamMap, "entries", M::ParamMapEntries, Method(0)),
        (C::ParamMap, "forEach", M::ParamMapForEach, Method(1)),
        (C::Buffer, "sampleRate", M::BufferRate, Accessor(None)),
        (C::Buffer, "length", M::Length, Accessor(None)),
        (C::Buffer, "duration", M::Duration, Accessor(None)),
        (
            C::Buffer,
            "numberOfChannels",
            M::NumberOfChannels,
            Accessor(None),
        ),
        (C::Buffer, "getChannelData", M::GetChannelData, Method(1)),
        (C::Buffer, "copyFromChannel", M::CopyFromChannel, Method(2)),
        (C::Buffer, "copyToChannel", M::CopyToChannel, Method(2)),
        (
            C::Convolver,
            "buffer",
            M::ConvolverBuffer,
            Accessor(Some(M::SetConvolverBuffer)),
        ),
        (
            C::Convolver,
            "normalize",
            M::ConvolverNormalize,
            Accessor(Some(M::SetConvolverNormalize)),
        ),
        (
            C::WaveShaper,
            "curve",
            M::WaveShaperCurve,
            Accessor(Some(M::SetWaveShaperCurve)),
        ),
        (
            C::WaveShaper,
            "oversample",
            M::WaveShaperOversample,
            Accessor(Some(M::SetWaveShaperOversample)),
        ),
        (
            C::MediaStreamDestination,
            "stream",
            M::MediaStreamDestStream,
            Accessor(None),
        ),
        (
            C::MediaElementSource,
            "mediaElement",
            M::MediaElement,
            Accessor(None),
        ),
        (
            C::MediaStreamSource,
            "mediaStream",
            M::MediaStream,
            Accessor(None),
        ),
        (
            C::Listener,
            "positionX",
            M::NodeParam(C::Listener, 0),
            Accessor(None),
        ),
        (
            C::Listener,
            "positionY",
            M::NodeParam(C::Listener, 1),
            Accessor(None),
        ),
        (
            C::Listener,
            "positionZ",
            M::NodeParam(C::Listener, 2),
            Accessor(None),
        ),
        (
            C::Listener,
            "forwardX",
            M::NodeParam(C::Listener, 3),
            Accessor(None),
        ),
        (
            C::Listener,
            "forwardY",
            M::NodeParam(C::Listener, 4),
            Accessor(None),
        ),
        (
            C::Listener,
            "forwardZ",
            M::NodeParam(C::Listener, 5),
            Accessor(None),
        ),
        (
            C::Listener,
            "upX",
            M::NodeParam(C::Listener, 6),
            Accessor(None),
        ),
        (
            C::Listener,
            "upY",
            M::NodeParam(C::Listener, 7),
            Accessor(None),
        ),
        (
            C::Listener,
            "upZ",
            M::NodeParam(C::Listener, 8),
            Accessor(None),
        ),
        (
            C::Listener,
            "setPosition",
            M::ListenerSetPosition,
            Method(3),
        ),
        (
            C::Listener,
            "setOrientation",
            M::ListenerSetOrientation,
            Method(6),
        ),
        (
            C::Panner,
            "panningModel",
            M::SpatialPanningModel,
            Accessor(Some(M::SetSpatialPanningModel)),
        ),
        (
            C::Panner,
            "distanceModel",
            M::SpatialDistanceModel,
            Accessor(Some(M::SetSpatialDistanceModel)),
        ),
        (
            C::Panner,
            "refDistance",
            M::SpatialRefDistance,
            Accessor(Some(M::SetSpatialRefDistance)),
        ),
        (
            C::Panner,
            "maxDistance",
            M::SpatialMaxDistance,
            Accessor(Some(M::SetSpatialMaxDistance)),
        ),
        (
            C::Panner,
            "rolloffFactor",
            M::SpatialRolloffFactor,
            Accessor(Some(M::SetSpatialRolloffFactor)),
        ),
        (
            C::Panner,
            "coneInnerAngle",
            M::SpatialConeInnerAngle,
            Accessor(Some(M::SetSpatialConeInnerAngle)),
        ),
        (
            C::Panner,
            "coneOuterAngle",
            M::SpatialConeOuterAngle,
            Accessor(Some(M::SetSpatialConeOuterAngle)),
        ),
        (
            C::Panner,
            "coneOuterGain",
            M::SpatialConeOuterGain,
            Accessor(Some(M::SetSpatialConeOuterGain)),
        ),
        (
            C::Panner,
            "positionX",
            M::NodeParam(C::Panner, 0),
            Accessor(None),
        ),
        (
            C::Panner,
            "positionY",
            M::NodeParam(C::Panner, 1),
            Accessor(None),
        ),
        (
            C::Panner,
            "positionZ",
            M::NodeParam(C::Panner, 2),
            Accessor(None),
        ),
        (
            C::Panner,
            "orientationX",
            M::NodeParam(C::Panner, 3),
            Accessor(None),
        ),
        (
            C::Panner,
            "orientationY",
            M::NodeParam(C::Panner, 4),
            Accessor(None),
        ),
        (
            C::Panner,
            "orientationZ",
            M::NodeParam(C::Panner, 5),
            Accessor(None),
        ),
        (C::Panner, "setPosition", M::SpatialSetPosition, Method(3)),
        (
            C::Panner,
            "setOrientation",
            M::SpatialSetOrientation,
            Method(3),
        ),
        (
            C::BaseContext,
            "createOscillator",
            M::CreateOscillator,
            Method(0),
        ),
        (
            C::BaseContext,
            "createConstantSource",
            M::CreateConstantSource,
            Method(0),
        ),
        (
            C::BaseContext,
            "createIIRFilter",
            M::CreateIirFilter,
            Method(2),
        ),
        (
            C::BaseContext,
            "createChannelSplitter",
            M::CreateChannelSplitter,
            Method(0),
        ),
        (
            C::BaseContext,
            "createChannelMerger",
            M::CreateChannelMerger,
            Method(0),
        ),
        (
            C::BaseContext,
            "createPeriodicWave",
            M::CreatePeriodicWave,
            Method(2),
        ),
        (
            C::OfflineContext,
            "startRendering",
            M::StartRendering,
            Method(0),
        ),
        (C::OfflineContext, "suspend", M::SuspendOffline, Method(1)),
        (C::OfflineContext, "resume", M::ResumeOffline, Method(0)),
        (
            C::OfflineContext,
            "length",
            M::OfflineLength,
            Accessor(None),
        ),
        (
            C::Oscillator,
            "type",
            M::OscillatorType,
            Accessor(Some(M::SetOscillatorType)),
        ),
        (
            C::Oscillator,
            "frequency",
            M::NodeParam(C::Oscillator, 0),
            Accessor(None),
        ),
        (
            C::Oscillator,
            "detune",
            M::NodeParam(C::Oscillator, 1),
            Accessor(None),
        ),
        (
            C::Oscillator,
            "setPeriodicWave",
            M::SetPeriodicWave,
            Method(1),
        ),
        (
            C::ConstantSource,
            "offset",
            M::NodeParam(C::ConstantSource, 0),
            Accessor(None),
        ),
        (
            C::IirFilter,
            "getFrequencyResponse",
            M::IirGetFrequencyResponse,
            Method(3),
        ),
        (
            C::Param,
            "setValueCurveAtTime",
            M::ParamSetValueCurveAtTime,
            Method(3),
        ),
        (
            C::Param,
            "cancelAndHoldAtTime",
            M::ParamCancelAndHoldAtTime,
            Method(1),
        ),
        (
            C::Param,
            "automationRate",
            M::ParamAutomationRate,
            Accessor(Some(M::SetParamAutomationRate)),
        ),
    ]
};

pub(super) struct AudioInterfaces(Vec<(AudioClass, ObjectHandle)>);

impl AudioInterfaces {
    pub(super) fn remove_secure_members(&self) {
        self.prototype(AudioClass::BaseContext)
            .borrow_mut()
            .remove("audioWorklet");
    }

    fn prototype(&self, class: AudioClass) -> ObjectHandle {
        self.0
            .iter()
            .find(|(each, _)| *each == class)
            .map(|(_, prototype)| prototype.clone())
            .expect("every audio interface has a prototype")
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn define_audio_members(build: &Builder, class: AudioClass, prototype: &ObjectHandle) {
    for &(_, key, member, kind) in MEMBERS.iter().filter(|entry| entry.0 == class) {
        let function = |native: AudioMember, name: &str, length: u32| {
            Value::Object(build.function(Native::Audio(native), name, length))
        };
        let property = match kind {
            Member::Method(length) => Property {
                enumerable: true,
                ..Property::data(function(member, key, length))
            },
            Member::Accessor(setter) => Property {
                slot: Slot::accessor(
                    Some(function(member, &format!("get {key}"), 0)),
                    setter.map(|setter| function(setter, &format!("set {key}"), 1)),
                ),
                enumerable: true,
                writable: false,
                configurable: true,
            },
        };
        prototype.borrow_mut().define(key.to_string(), property);
    }
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn create(
    build: &Builder,
    event_target: &ObjectHandle,
    object_prototype: &ObjectHandle,
    message_port: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> AudioInterfaces {
    let mut prototypes: Vec<(AudioClass, ObjectHandle)> = Vec::new();
    for &(class, name, parent, length) in INTERFACES {
        let base = match parent {
            Some(parent) => AudioInterfaces(prototypes.clone()).prototype(parent),
            None if matches!(
                class,
                AudioClass::Param
                    | AudioClass::Buffer
                    | AudioClass::Worklet
                    | AudioClass::SinkInfo
                    | AudioClass::ParamMap
                    | AudioClass::PeriodicWave
                    | AudioClass::Listener
            ) =>
            {
                object_prototype.clone()
            }
            None => event_target.clone(),
        };
        let prototype = new_object(JsObject::with_prototype(Some(base), ObjectClass::Ordinary));
        define_audio_members(build, class, &prototype);
        prototype.borrow_mut().define(
            symbol_key!(toStringTag).to_string(),
            Property::hidden(Value::String(name.into())),
        );
        let constructor =
            build.constructor(Native::AudioConstructor(class), name, length, &prototype);
        globals.push((name, Value::Object(constructor)));
        prototypes.push((class, prototype));
    }
    let port_proto = new_object(JsObject::with_prototype(
        Some(message_port.clone()),
        ObjectClass::Ordinary,
    ));
    define_audio_members(build, AudioClass::WorkletPort, &port_proto);
    prototypes.push((AudioClass::WorkletPort, port_proto));
    AudioInterfaces(prototypes)
}

pub(super) fn class_name(class: AudioClass) -> &'static str {
    INTERFACES
        .iter()
        .find(|entry| entry.0 == class)
        .map_or("AudioNode", |entry| entry.1)
}

fn inherits(class: AudioClass, ancestor: AudioClass) -> bool {
    let mut current = Some(class);
    while let Some(each) = current {
        if each == ancestor {
            return true;
        }
        current = INTERFACES
            .iter()
            .find(|entry| entry.0 == each)
            .and_then(|entry| entry.2);
    }
    false
}

fn owner(member: AudioMember) -> AudioClass {
    MEMBERS
        .iter()
        .find(|entry| {
            entry.2 == member
                || matches!(entry.3, Member::Accessor(Some(setter)) if setter == member)
        })
        .map(|entry| entry.0)
        .expect("every audio member is in the table")
}

fn object_id(object: &ObjectHandle) -> Option<u32> {
    match object.borrow().class {
        ObjectClass::EventTarget(id) => Some(id),
        _ => None,
    }
}

fn audio_id(value: &Value) -> Option<u32> {
    match value {
        Value::Object(object) => object_id(object),
        _ => None,
    }
}

fn to_u32(number: f64) -> u32 {
    if number.is_finite() {
        number.trunc().rem_euclid(4_294_967_296.0) as u32
    } else {
        0
    }
}

fn read_floats(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| f32::from_le_bytes(*bytes))
        .collect()
}

fn write_floats(bytes: &mut [u8], samples: &[f32]) {
    for (slot, sample) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(samples) {
        *slot = sample.to_le_bytes();
    }
}

fn view_floats(view: &TypedArrayHandle) -> Vec<f32> {
    let view = view.borrow();
    let bytes = view.buffer.borrow();
    read_floats(&bytes.slice(typed::byte_range(&view)).unwrap_or_default())
}

fn fill_view(view: &TypedArrayHandle, samples: &[f32]) {
    let view = view.borrow();
    let range = typed::byte_range(&view);
    if let Some(window) = view.buffer.borrow_mut().bytes.get_mut(range) {
        write_floats(window, samples);
    }
}

type Decoded = (u64, Option<Vec<Vec<f32>>>);

#[derive(Clone, Debug)]
struct WorkletParamDesc {
    name: String,
    default_value: f32,
    min_value: f32,
    max_value: f32,
    k_rate: bool,
}

type WorkletModuleResult = Result<Vec<(String, Vec<WorkletParamDesc>)>, String>;

enum WorkletCommand {
    AddModule {
        source: String,
        reply: Sender<WorkletModuleResult>,
    },
    CreateProcessor {
        id: u64,
        name: String,
        options: CloneValue,
        reply: Sender<Result<(), String>>,
    },
    PostToProcessor {
        id: u64,
        message: CloneValue,
    },
    Process {
        id: u64,
        block: WorkletBlock,
        reply: Sender<Result<(Vec<f32>, bool), String>>,
    },
    Shutdown,
}

// one quantum for a processor, channel after channel
struct WorkletBlock {
    samples: Vec<f32>,
    inputs: Vec<usize>,
    outputs: Vec<usize>,
    params: Vec<(String, Vec<f32>)>,
    quantum: Quantum,
}

enum WorkletEvent {
    PortMessage {
        processor_id: u64,
        message: CloneValue,
    },
    ProcessorError {
        node_id: u32,
        message: String,
    },
}

struct JsWorkletHandle {
    tx: SyncSender<WorkletCommand>,
    id: u64,
    node_id: Arc<AtomicU32>,
    names: Vec<String>,
    events: Sender<WorkletEvent>,
    stop: Arc<AtomicBool>,
    // after an error a processor is never called again
    stopped: bool,
}

impl Processor for JsWorkletHandle {
    fn process(
        &mut self,
        inputs: &[Block],
        outputs: &mut [Block],
        params: &[Values],
        quantum: Quantum,
    ) -> bool {
        if self.stopped || self.stop.load(Ordering::Acquire) {
            return false;
        }
        let mut samples = Vec::new();
        for input in inputs {
            for channel in 0..input.channels {
                samples.extend(input.data[channel..].iter().step_by(input.channels));
            }
        }
        let params = self.names.iter().zip(params).map(|(name, values)| {
            let count = if values.constant {
                1
            } else {
                values.data.len()
            };
            (name.clone(), values.data[..count].to_vec())
        });
        let block = WorkletBlock {
            samples,
            inputs: inputs.iter().map(|input| input.channels).collect(),
            outputs: outputs.iter().map(|output| output.channels).collect(),
            params: params.collect(),
            quantum,
        };
        let (reply, answer) = channel();
        let id = self.id;
        if self
            .tx
            .send(WorkletCommand::Process { id, block, reply })
            .is_err()
        {
            return false;
        }
        match answer.recv() {
            Ok(Ok((samples, keep_alive))) => {
                let mut planes = samples.as_chunks::<{ web_audio::QUANTUM }>().0.iter();
                for output in outputs {
                    for channel in 0..output.channels {
                        let slots = output.data[channel..].iter_mut().step_by(output.channels);
                        for (slot, sample) in slots.zip(planes.next().into_iter().flatten()) {
                            *slot = *sample;
                        }
                    }
                }
                keep_alive
            }
            Ok(Err(message)) => {
                let _ = self.events.send(WorkletEvent::ProcessorError {
                    node_id: self.node_id.load(Ordering::Acquire),
                    message,
                });
                self.stopped = true;
                false
            }
            Err(_) => false,
        }
    }
}

struct WorkletHost {
    tx: SyncSender<WorkletCommand>,
    event_tx: Sender<WorkletEvent>,
    event_rx: Receiver<WorkletEvent>,
    registered: HashMap<String, Vec<WorkletParamDesc>>,
    next_processor_id: u64,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for WorkletHost {
    fn drop(&mut self) {
        // mark stop before try_send so a full channel still wakes and exits cleanly
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.tx.try_send(WorkletCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

const WORKLET_BOOTSTRAP_JS: &str = r#"
globalThis.currentFrame = 0;
globalThis.currentTime = 0;
const __ceriRegistry = new Map();
const __ceriInstances = new Map();
let __ceriCreatingId = 0;
function __ceriMakePort(id) {
    return {
        onmessage: null,
        _listeners: [],
        postMessage(data) { __ceriPortPost(id, data); },
        addEventListener(type, fn) {
            if (type === "message" && typeof fn === "function") this._listeners.push(fn);
        },
        removeEventListener(type, fn) {
            if (type === "message") this._listeners = this._listeners.filter(f => f !== fn);
        },
        start() {},
        close() {}
    };
}
class AudioWorkletProcessor {
    constructor() {
        this.port = __ceriMakePort(__ceriCreatingId);
    }
}
globalThis.AudioWorkletProcessor = AudioWorkletProcessor;
globalThis.registerProcessor = function registerProcessor(name, ctor) {
    if (typeof name !== "string" || name.length === 0) {
        throw new DOMException("Processor name must be a non-empty string", "NotSupportedError");
    }
    if (typeof ctor !== "function") {
        throw new TypeError("Processor constructor must be a function");
    }
    if (__ceriRegistry.has(name)) {
        throw new DOMException("Processor '" + name + "' is already registered", "NotSupportedError");
    }
    const raw = ctor.parameterDescriptors;
    const descs = [];
    if (Array.isArray(raw)) {
        for (const d of raw) {
            if (!d || typeof d.name !== "string") continue;
            const def = Number.isFinite(d.defaultValue) ? d.defaultValue : 0;
            const min = Number.isFinite(d.minValue) ? d.minValue : -3.4028234663852886e38;
            const max = Number.isFinite(d.maxValue) ? d.maxValue : 3.4028234663852886e38;
            descs.push([d.name, def, min, max, d.automationRate === "k-rate"]);
        }
    }
    __ceriRegistry.set(name, { ctor, descs });
};
globalThis.__ceriListProcessors = function() {
    const out = [];
    for (const [name, entry] of __ceriRegistry.entries()) {
        out.push([name, entry.descs]);
    }
    return out;
};
globalThis.__ceriWorkletCreate = function(id, name, options) {
    const entry = __ceriRegistry.get(name);
    if (!entry) throw new DOMException("Unknown AudioWorkletProcessor '" + name + "'", "InvalidStateError");
    __ceriCreatingId = id;
    let inst;
    try {
        inst = new entry.ctor(options || {});
    } finally {
        __ceriCreatingId = 0;
    }
    __ceriInstances.set(id, inst);
};
globalThis.__ceriWorkletDeliver = function(id, data) {
    const inst = __ceriInstances.get(id);
    if (!inst || !inst.port) return;
    const ev = { type: "message", data };
    if (typeof inst.port.onmessage === "function") inst.port.onmessage(ev);
    for (const fn of inst.port._listeners.slice()) fn(ev);
};
globalThis.__ceriWorkletProcess = function(id, samples, inShape, outShape, names, values, frame, rate) {
    const inst = __ceriInstances.get(id);
    globalThis.currentFrame = frame;
    globalThis.currentTime = frame / rate;
    const size = 128;
    const flat = new Float32Array(outShape.reduce((sum, count) => sum + count, 0) * size);
    if (!inst || typeof inst.process !== "function") return [false, flat];
    const planes = (data, shape) => {
        let at = 0;
        return shape.map(count => Array.from({ length: count }, () => data.subarray(at, at += size)));
    };
    const params = Object.create(null);
    names.forEach((name, index) => { params[name] = values[index]; });
    return [Boolean(inst.process(planes(samples, inShape), planes(flat, outShape), params)), flat];
};
"#;

#[cfg_attr(debug_assertions, inline(never))]
fn worklet_thread_main(
    rate: u32,
    policy: PagePolicy,
    rx: Receiver<WorkletCommand>,
    event_tx: Sender<WorkletEvent>,
    stop: Arc<AtomicBool>,
) {
    let Ok(document) = crate::dom::Document::parse("<html><body></body></html>") else {
        return;
    };
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime.install_policy(policy);
    runtime.audio.worklet_port_out = Some(event_tx.clone());
    let post_fn = runtime.native_function(Native::AudioWorkletPortPost, "__ceriPortPost", 2);
    runtime
        .global
        .borrow_mut()
        .values
        .insert("__ceriPortPost".to_string(), post_fn);
    runtime
        .global
        .borrow_mut()
        .values
        .insert("sampleRate".to_string(), Value::Number(f64::from(rate)));
    if runtime.execute(WORKLET_BOOTSTRAP_JS).is_err() {
        return;
    }
    while !stop.load(Ordering::SeqCst) {
        let Ok(cmd) = rx.recv() else {
            break;
        };
        if stop.load(Ordering::SeqCst) {
            break;
        }
        match cmd {
            WorkletCommand::Shutdown => break,
            WorkletCommand::AddModule { source, reply } => {
                let res = worklet_exec_add_module(&mut runtime, &source);
                let _ = reply.send(res);
            }
            WorkletCommand::CreateProcessor {
                id,
                name,
                options,
                reply,
            } => {
                let res = worklet_exec_create(&mut runtime, id, &name, options);
                let _ = reply.send(res);
            }
            WorkletCommand::PostToProcessor { id, message } => {
                let _ = worklet_exec_deliver(&mut runtime, id, message);
            }
            WorkletCommand::Process { id, block, reply } => {
                let _ = reply.send(worklet_exec_process(&mut runtime, id, block));
            }
        }
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn worklet_exec_add_module(
    runtime: &mut ScriptRuntime,
    source: &str,
) -> Result<Vec<(String, Vec<WorkletParamDesc>)>, String> {
    runtime.execute(source).map_err(|e| e.message)?;
    let list_fn = runtime
        .global
        .borrow()
        .values
        .get("__ceriListProcessors")
        .cloned()
        .unwrap_or(Value::Undefined);
    let listed = runtime
        .call_function(list_fn, Value::Undefined, Vec::new())
        .map_err(|e| e.message)?;
    let entries = runtime.iterate_to_vec(listed).map_err(|e| e.message)?;
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let pair = runtime.iterate_to_vec(entry).map_err(|e| e.message)?;
        let name = pair.first().map(Value::string_value).unwrap_or_default();
        let raw_descs = pair
            .get(1)
            .cloned()
            .map(|v| runtime.iterate_to_vec(v))
            .transpose()
            .map_err(|e| e.message)?
            .unwrap_or_default();
        let mut descs = Vec::with_capacity(raw_descs.len());
        for d in raw_descs {
            let fields = runtime.iterate_to_vec(d).map_err(|e| e.message)?;
            if fields.len() >= 5 {
                descs.push(WorkletParamDesc {
                    name: fields[0].string_value(),
                    default_value: fields[1].number().unwrap_or(0.0) as f32,
                    min_value: fields[2].number().unwrap_or(f64::from(f32::MIN)) as f32,
                    max_value: fields[3].number().unwrap_or(f64::from(f32::MAX)) as f32,
                    k_rate: fields[4].truthy(),
                });
            }
        }
        out.push((name, descs));
    }
    Ok(out)
}

#[cfg_attr(debug_assertions, inline(never))]
fn worklet_exec_create(
    runtime: &mut ScriptRuntime,
    id: u64,
    name: &str,
    options: CloneValue,
) -> Result<(), String> {
    let opts_val = options.into_value().map_err(|e| e.message)?;
    let create_fn = runtime
        .global
        .borrow()
        .values
        .get("__ceriWorkletCreate")
        .cloned()
        .unwrap_or(Value::Undefined);
    runtime
        .call_function(
            create_fn,
            Value::Undefined,
            vec![
                Value::Number(id as f64),
                Value::String(name.into()),
                opts_val,
            ],
        )
        .map_err(|e| e.message)?;
    Ok(())
}

#[cfg_attr(debug_assertions, inline(never))]
fn worklet_exec_deliver(
    runtime: &mut ScriptRuntime,
    id: u64,
    message: CloneValue,
) -> Result<(), String> {
    let data = message.into_value().map_err(|e| e.message)?;
    let deliver_fn = runtime
        .global
        .borrow()
        .values
        .get("__ceriWorkletDeliver")
        .cloned()
        .unwrap_or(Value::Undefined);
    runtime
        .call_function(
            deliver_fn,
            Value::Undefined,
            vec![Value::Number(id as f64), data],
        )
        .map_err(|e| e.message)?;
    Ok(())
}

#[cfg_attr(debug_assertions, inline(never))]
fn worklet_exec_process(
    runtime: &mut ScriptRuntime,
    id: u64,
    block: WorkletBlock,
) -> Result<(Vec<f32>, bool), String> {
    let floats = |samples: Vec<f32>| {
        let bytes: Vec<u8> = samples.into_iter().flat_map(f32::to_le_bytes).collect();
        let length = bytes.len();
        let bytes = Rc::new(RefCell::new(bytes.into()));
        typed::new_typed(ElementKind::Float32, bytes, 0, length)
    };
    let shape = |counts: Vec<usize>| {
        let counts = counts.into_iter().map(|count| Value::Number(count as f64));
        ScriptRuntime::new_array(counts.collect())
    };
    let (names, values): (Vec<Value>, Vec<Value>) = block
        .params
        .into_iter()
        .map(|(name, values)| (Value::String(name.into()), floats(values)))
        .unzip();
    let run = runtime
        .global
        .borrow()
        .values
        .get("__ceriWorkletProcess")
        .cloned()
        .unwrap_or(Value::Undefined);
    let answer = runtime
        .call_function(
            run,
            Value::Undefined,
            vec![
                Value::Number(id as f64),
                floats(block.samples),
                shape(block.inputs),
                shape(block.outputs),
                ScriptRuntime::new_array(names),
                ScriptRuntime::new_array(values),
                Value::Number(block.quantum.frame as f64),
                Value::Number(f64::from(block.quantum.rate)),
            ],
        )
        .map_err(|e| e.message)?;
    let pair = runtime.iterate_to_vec(answer).map_err(|e| e.message)?;
    let samples = match pair.get(1) {
        Some(Value::TypedArray(view)) => view_floats(view),
        _ => Vec::new(),
    };
    Ok((samples, pair.first().is_some_and(Value::truthy)))
}

impl WorkletHost {
    fn spawn(rate: u32, policy: PagePolicy) -> Result<Self, String> {
        let (tx, rx) = sync_channel(64);
        let (event_tx, event_rx) = channel();
        let ev_tx_thread = event_tx.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let thread = std::thread::Builder::new()
            .name("ceri-audio-worklet".to_string())
            .spawn(move || worklet_thread_main(rate, policy, rx, ev_tx_thread, stop_thread))
            .map_err(|e| e.to_string())?;
        Ok(Self {
            tx,
            event_tx,
            event_rx,
            registered: HashMap::default(),
            next_processor_id: 1,
            stop,
            thread: Some(thread),
        })
    }
}

#[derive(Default)]
pub(super) struct AudioState {
    device: Option<Rc<dyn AudioDevice>>,
    waker: Option<Waker>,
    muted: bool,
    objects: HashMap<u32, AudioObject>,
    decodes: Vec<Decoding>,
    next_decode: u64,
    finished: Option<(Sender<Decoded>, Receiver<Decoded>)>,
    rendered: Option<(Sender<Rendered>, Receiver<Rendered>)>,
    scripted: Option<(Sender<ScriptBlock>, Receiver<ScriptBlock>)>,
    worklet_port_out: Option<Sender<WorkletEvent>>,
}

impl AudioState {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        for object in self.objects.values() {
            match object {
                AudioObject::Context(ctx) => {
                    tracer.mark_object(ctx.destination.clone());
                    tracer.mark_object(ctx.worklet.clone());
                    tracer.mark_object(ctx.listener.clone());
                    if let Some(sink) = &ctx.sink {
                        tracer.mark_object(sink.clone());
                    }
                    if let Some(offline) = &ctx.offline {
                        for promise in offline.promise.iter().chain(offline.suspends.values()) {
                            tracer.trace_promise(promise);
                        }
                    }
                }
                AudioObject::Node(node) => {
                    for param in &node.params {
                        tracer.mark_object(param.clone());
                    }
                    for link in &node.outputs {
                        tracer.mark_object(link.target.clone());
                    }
                    match &node.kind {
                        NodeKind::Plain | NodeKind::Analyser(_) | NodeKind::MediaElement(_) => {}
                        NodeKind::StreamSource { stream, track } => {
                            tracer.mark_object(stream.clone());
                            tracer.mark_object(track.clone());
                        }
                        NodeKind::Source(SourceState { buffer, .. })
                        | NodeKind::Convolver { buffer, .. } => {
                            if let Some(buffer) = buffer {
                                tracer.mark_object(buffer.clone());
                            }
                        }
                        NodeKind::WaveShaper { curve_view, .. } => {
                            if let Some(view) = curve_view {
                                tracer.trace_typed_array(view);
                            }
                        }
                        NodeKind::StreamDestination(stream) => tracer.mark_object(stream.clone()),
                        NodeKind::Script(script) => {
                            for buffer in script.input.iter().chain(&script.output) {
                                tracer.mark_object(buffer.clone());
                            }
                        }
                        NodeKind::Worklet(worklet) => {
                            tracer.mark_object(worklet.params_map.clone());
                            tracer.mark_object(worklet.port.clone());
                        }
                    }
                }
                AudioObject::Listener(listener) => {
                    for param in &listener.params {
                        tracer.mark_object(param.clone());
                    }
                }
                AudioObject::Worklet(_)
                | AudioObject::SinkInfo
                | AudioObject::WorkletPort(_)
                | AudioObject::Param(_)
                | AudioObject::Wave(_) => {}
                AudioObject::ParamMap(map) => {
                    for (_, p) in &map.entries {
                        tracer.mark_object(p.clone());
                    }
                }
                AudioObject::Buffer(buf) => {
                    for view in buf.views.iter().flatten() {
                        tracer.trace_typed_array(view);
                    }
                }
            }
        }
        for decode in &self.decodes {
            tracer.trace_promise(&decode.promise);
            tracer.trace_value(&decode.success);
            tracer.trace_value(&decode.failure);
        }
    }
}

struct Decoding {
    key: u64,
    promise: PromiseHandle,
    success: Value,
    failure: Value,
    rate: u32,
}

enum AudioObject {
    Context(ContextState),
    Node(NodeState),
    Listener(ListenerState),
    // the answer to sinkId for a context that plays nowhere
    SinkInfo,
    Worklet(u32),
    WorkletPort(WorkletPortState),
    Param(ParamState),
    ParamMap(ParamMapState),
    Buffer(BufferState),
    Wave(Arc<Wave>),
}

struct ListenerState {
    // position, forward and up, three axes each
    params: Vec<ObjectHandle>,
}

struct WorkletPortState {
    context: u32,
    processor_id: u64,
    closed: bool,
}

struct ParamMapState {
    entries: Vec<(String, ObjectHandle)>,
}

struct ContextState {
    render: AudioRender,
    output: Option<Box<dyn AudioOutput>>,
    rate: u32,
    state: &'static str,
    destination: ObjectHandle,
    worklet: ObjectHandle,
    listener: ObjectHandle,
    playing: Vec<u32>,
    graph: Arc<Mutex<Graph>>,
    worklet_host: Option<WorkletHost>,
    offline: Option<Box<Offline>>,
    // set while the context plays nowhere
    sink: Option<ObjectHandle>,
    base_latency: f64,
}

// a context that renders as fast as it can into a buffer
struct Offline {
    channels: usize,
    length: usize,
    started: bool,
    promise: Option<PromiseHandle>,
    // the frames to stop at, for script to change the graph there
    suspends: BTreeMap<u64, PromiseHandle>,
    pcm: Vec<f32>,
    // the script processors' buffers the renderer waits for, and the word that one was answered
    awaited: Arc<AtomicU32>,
    answered: Option<Sender<()>>,
    // the frame of the quantum whose buffer the page is answering, its time meanwhile
    processing: Option<u64>,
}

struct Rendered {
    context: u32,
    pcm: Vec<f32>,
    ended: Vec<u32>,
}

// a media element's sound taken into a context, in place of speakers of its own
#[derive(Clone)]
pub(super) struct Capture {
    // keeps the node while its element is around, until the context closes
    node: Option<ObjectHandle>,
    render: AudioRender,
    rate: u32,
    unit: SharedUnit,
}

impl Capture {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        if let Some(node) = &self.node {
            tracer.mark_object(node.clone());
        }
    }

    pub(super) fn release(&mut self, context: &AudioRender) {
        if self.render.same(context) {
            self.node = None;
        }
    }
}

struct Captured(Capture);

impl AudioOutput for Captured {
    fn sample_rate(&self) -> u32 {
        self.0.rate
    }
}

impl Drop for Captured {
    fn drop(&mut self) {
        lock(&self.0.unit).dsp = Dsp::Media(None);
    }
}

struct NodeState {
    context: u32,
    class: AudioClass,
    unit: SharedUnit,
    params: Vec<ObjectHandle>,
    // what this one feeds, kept alive by the connection as in a browser
    outputs: Vec<Link>,
    kind: NodeKind,
}

struct Link {
    edge: Edge,
    target: ObjectHandle,
}

#[derive(Clone, Copy)]
struct AnalyserState {
    min_db: f64,
    max_db: f64,
    smoothing: f64,
}

struct WorkletNodeState {
    processor_id: u64,
    params_map: ObjectHandle,
    port: ObjectHandle,
    port_id: u32,
}

enum NodeKind {
    Plain,
    Source(SourceState),
    Analyser(AnalyserState),
    Convolver {
        buffer: Option<ObjectHandle>,
        normalize: bool,
    },
    WaveShaper {
        curve_view: Option<TypedArrayHandle>,
        oversample: WaveShaperOversample,
    },
    StreamDestination(ObjectHandle),
    MediaElement(ElementHandle),
    StreamSource {
        stream: ObjectHandle,
        track: ObjectHandle,
    },
    Worklet(WorkletNodeState),
    Script(Box<ScriptState>),
}

// the page's half of a ScriptProcessorNode; all its events show the same two buffers
struct ScriptState {
    size: usize,
    input: Option<ObjectHandle>,
    output: Option<ObjectHandle>,
    answers: Sender<Vec<Arc<[f32]>>>,
}

#[derive(Default)]
struct SourceState {
    buffer: Option<ObjectHandle>,
    // once set to a buffer, a source never takes another
    had_buffer: bool,
    // when, offset and duration from start(), in seconds
    start: Option<(f64, f64, Option<f64>)>,
    playing: bool,
}

struct ParamState {
    param: Param,
    context: u32,
    // the node it belongs to and its place there, or none for a listener's
    owner: Option<(u32, usize)>,
}

// the samples are the buffer's own; a channel's Float32Array exists only while script holds it
struct BufferState {
    rate: f32,
    length: usize,
    channels: Vec<Arc<[f32]>>,
    views: Vec<Option<TypedArrayHandle>>,
}

impl AudioObject {
    fn class(&self) -> AudioClass {
        match self {
            Self::Context(context) if context.offline.is_some() => AudioClass::OfflineContext,
            Self::Context(_) => AudioClass::Context,
            Self::Wave(_) => AudioClass::PeriodicWave,
            Self::Listener(_) => AudioClass::Listener,
            Self::Node(node) => node.class,
            Self::SinkInfo => AudioClass::SinkInfo,
            Self::Worklet(_) => AudioClass::Worklet,
            Self::WorkletPort(_) => AudioClass::WorkletPort,
            Self::Param(_) => AudioClass::Param,
            Self::ParamMap(_) => AudioClass::ParamMap,
            Self::Buffer(_) => AudioClass::Buffer,
        }
    }
}

impl BufferState {
    fn new(rate: f32, channels: Vec<Vec<f32>>) -> Self {
        Self {
            rate,
            length: channels.first().map_or(0, Vec::len),
            views: vec![None; channels.len()],
            channels: channels.into_iter().map(Arc::from).collect(),
        }
    }

    // gives every channel new samples, seen through the views script holds
    fn fill(&mut self, channels: Vec<Vec<f32>>) {
        for ((samples, view), data) in self.channels.iter_mut().zip(&self.views).zip(channels) {
            if let Some(view) = view {
                fill_view(view, &data);
            }
            *samples = data.into();
        }
    }

    // takes what script wrote through the channel's view
    fn sync(&mut self, channel: usize) {
        let Some(view) = &self.views[channel] else {
            return;
        };
        let view = view.borrow();
        let bytes = view.buffer.borrow();
        let Some(bytes) = bytes.slice(super::typed::byte_range(&view)) else {
            return;
        };
        let samples = &self.channels[channel];
        if bytes.len() != samples.len() * 4
            || samples
                .iter()
                .zip(bytes.as_chunks::<4>().0)
                .all(|(sample, bytes)| sample.to_le_bytes() == *bytes)
        {
            return;
        }
        self.channels[channel] = read_floats(&bytes).into();
    }

    fn view(&mut self, channel: usize) -> TypedArrayHandle {
        if let Some(view) = &self.views[channel] {
            return view.clone();
        }
        let bytes: Vec<u8> = self.channels[channel]
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let end = bytes.len();
        let Value::TypedArray(view) = typed::new_typed(
            ElementKind::Float32,
            Rc::new(RefCell::new(bytes.into())),
            0,
            end,
        ) else {
            unreachable!("new_typed makes typed arrays")
        };
        self.views[channel] = Some(view.clone());
        view
    }
}

impl AudioState {
    fn get(&self, id: u32) -> Option<&AudioObject> {
        self.objects.get(&id)
    }

    fn context(&mut self, id: u32) -> &mut ContextState {
        match self.objects.get_mut(&id) {
            Some(AudioObject::Context(context)) => context,
            _ => unreachable!("checked against the member's interface"),
        }
    }

    fn node(&mut self, id: u32) -> &mut NodeState {
        match self.objects.get_mut(&id) {
            Some(AudioObject::Node(node)) => node,
            _ => unreachable!("checked against the member's interface"),
        }
    }

    fn listener(&mut self, id: u32) -> &mut ListenerState {
        match self.objects.get_mut(&id) {
            Some(AudioObject::Listener(listener)) => listener,
            _ => unreachable!("checked against the member's interface"),
        }
    }

    fn source(&mut self, id: u32) -> &mut SourceState {
        match &mut self.node(id).kind {
            NodeKind::Source(source) => source,
            _ => unreachable!("checked against the member's interface"),
        }
    }

    fn param(&mut self, id: u32) -> &mut ParamState {
        match self.objects.get_mut(&id) {
            Some(AudioObject::Param(param)) => param,
            _ => unreachable!("checked against the member's interface"),
        }
    }

    fn buffer(&mut self, id: u32) -> &mut BufferState {
        match self.objects.get_mut(&id) {
            Some(AudioObject::Buffer(buffer)) => buffer,
            _ => unreachable!("checked against the member's interface"),
        }
    }

    fn offline(&mut self, id: u32) -> &mut Offline {
        self.context(id)
            .offline
            .as_mut()
            .expect("checked against the member's interface")
    }

    fn unit(&mut self, id: u32) -> SharedUnit {
        self.node(id).unit.clone()
    }

    fn offline_mut(&mut self, context: u32) -> Option<&mut Offline> {
        match self.objects.get_mut(&context) {
            Some(AudioObject::Context(context)) => context.offline.as_deref_mut(),
            _ => None,
        }
    }

    fn now(&self, context: u32) -> f64 {
        match self.get(context) {
            Some(AudioObject::Context(context)) => {
                let frames = match &context.offline {
                    Some(offline) => offline
                        .processing
                        .unwrap_or_else(|| lock(&context.graph).frame()),
                    None => context.render.frames(),
                };
                frames as f64 / f64::from(context.rate)
            }
            _ => 0.0,
        }
    }

    pub(super) fn open(&self, rate: Option<u32>, render: &AudioRender) -> Box<dyn AudioOutput> {
        self.device
            .as_ref()
            .and_then(|device| device.open(rate, render.clone()).ok())
            .unwrap_or_else(|| Box::new(Clock::start(rate.unwrap_or(48_000), render.clone())))
    }

    // a media element's way out: the node that captured it or the speakers
    pub(super) fn open_media(
        &self,
        capture: Option<Capture>,
        rate: u32,
        render: &AudioRender,
    ) -> Box<dyn AudioOutput> {
        let Some(capture) = capture else {
            return self.open(Some(rate), render);
        };
        lock(&capture.unit).dsp = Dsp::Media(Some(render.clone()));
        Box::new(Captured(capture))
    }

    fn output_latency(&mut self, context: u32) -> f64 {
        let context = self.context(context);
        if context.render.frames() == 0 {
            return 0.0;
        }
        context.render.latency()
    }

    pub(super) fn set_host_muted(&mut self, muted: bool) {
        self.muted = muted;
        for object in self.objects.values() {
            if let AudioObject::Context(ctx) = object {
                ctx.render.set_muted(muted || ctx.sink.is_some());
            }
        }
    }

    pub(super) fn is_playing_audio(&self) -> bool {
        self.objects.values().any(|object| {
            matches!(
                object,
                AudioObject::Context(ctx)
                    if ctx.state == "running"
                        && ctx.offline.is_none()
                        && (!ctx.playing.is_empty() || ctx.worklet_host.is_some())
            )
        })
    }
}

fn unbounded(value: f32) -> Param {
    Param::new(value, f32::MIN, f32::MAX)
}

fn parse_biquad_type(name: &str) -> Option<BiquadFilterType> {
    Some(match name {
        "lowpass" => BiquadFilterType::Lowpass,
        "highpass" => BiquadFilterType::Highpass,
        "bandpass" => BiquadFilterType::Bandpass,
        "lowshelf" => BiquadFilterType::Lowshelf,
        "highshelf" => BiquadFilterType::Highshelf,
        "peaking" => BiquadFilterType::Peaking,
        "notch" => BiquadFilterType::Notch,
        "allpass" => BiquadFilterType::Allpass,
        _ => return None,
    })
}

fn biquad_type_name(kind: BiquadFilterType) -> &'static str {
    match kind {
        BiquadFilterType::Lowpass => "lowpass",
        BiquadFilterType::Highpass => "highpass",
        BiquadFilterType::Bandpass => "bandpass",
        BiquadFilterType::Lowshelf => "lowshelf",
        BiquadFilterType::Highshelf => "highshelf",
        BiquadFilterType::Peaking => "peaking",
        BiquadFilterType::Notch => "notch",
        BiquadFilterType::Allpass => "allpass",
    }
}

fn parse_waveshaper_oversample(name: &str) -> Option<WaveShaperOversample> {
    Some(match name {
        "none" => WaveShaperOversample::None,
        "2x" => WaveShaperOversample::X2,
        "4x" => WaveShaperOversample::X4,
        _ => return None,
    })
}

fn waveshaper_oversample_name(kind: WaveShaperOversample) -> &'static str {
    match kind {
        WaveShaperOversample::None => "none",
        WaveShaperOversample::X2 => "2x",
        WaveShaperOversample::X4 => "4x",
    }
}

impl ScriptRuntime {
    pub(crate) fn set_audio(&mut self, device: Option<Rc<dyn AudioDevice>>, waker: Option<Waker>) {
        self.audio.device = device;
        self.audio.waker = waker;
    }

    pub fn set_audio_device(&mut self, device: Option<Rc<dyn AudioDevice>>) {
        self.audio.device = device;
    }

    pub(super) fn call_audio_worklet_port_post(
        &mut self,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let Some(sender) = self.audio.worklet_port_out.clone() else {
            return Ok(Value::Undefined);
        };
        let processor_id = arguments
            .first()
            .and_then(|v| v.number().ok())
            .unwrap_or(0.0) as u64;
        let payload = arguments.get(1).cloned().unwrap_or(Value::Undefined);
        let cloned = self.clone_payload(&payload)?;
        let _ = sender.send(WorkletEvent::PortMessage {
            processor_id,
            message: cloned,
        });
        Ok(Value::Undefined)
    }

    pub(super) fn prune_audio(&mut self) {
        let live = &self.event_targets;
        let mut dropped = Vec::new();
        self.audio.objects.retain(|id, object| {
            let kept = live.contains_key(id);
            if !kept && let AudioObject::Node(node) = object {
                dropped.push((*id, node.context));
            }
            kept
        });
        for (id, context) in dropped {
            if let Some(AudioObject::Context(context)) = self.audio.get(context) {
                lock(&context.graph).abandon(id);
            }
        }
    }

    fn audio_error(&mut self, name: &str, message: &str) -> ScriptError {
        self.throw_value(dom_exception(name, message))
    }

    fn audio_prototype(
        &mut self,
        class: AudioClass,
        new_target: &Value,
    ) -> Result<ObjectHandle, ScriptError> {
        match new_target {
            Value::Object(_) => self.prototype_from_constructor(new_target),
            _ => Ok(self.intrinsics.audio.prototype(class)),
        }
    }

    fn finite(&mut self, value: Value, kind: &str) -> Result<f64, ScriptError> {
        let number = self.coerce_number(value)?;
        if number.is_finite() {
            Ok(number)
        } else {
            Err(self.type_error(format!("The provided {kind} value is non-finite.")))
        }
    }

    fn optional_finite(&mut self, value: Value, default: f64) -> Result<f64, ScriptError> {
        match value {
            Value::Undefined => Ok(default),
            value => self.finite(value, "double"),
        }
    }

    fn new_audio_object(&mut self, class: AudioClass, state: AudioObject) -> ObjectHandle {
        let prototype = self.intrinsics.audio.prototype(class);
        self.new_audio_object_with(prototype, state)
    }

    fn new_audio_object_with(
        &mut self,
        prototype: ObjectHandle,
        state: AudioObject,
    ) -> ObjectHandle {
        let object = self.new_event_target(prototype);
        let id = object_id(&object).expect("event targets have ids");
        self.audio.objects.insert(id, state);
        object
    }

    fn new_param(
        &mut self,
        context: u32,
        param: Param,
        owner: Option<(u32, usize)>,
    ) -> ObjectHandle {
        self.new_audio_object(
            AudioClass::Param,
            AudioObject::Param(ParamState {
                param,
                context,
                owner,
            }),
        )
    }

    fn add_node(
        &mut self,
        prototype: ObjectHandle,
        context: u32,
        class: AudioClass,
        unit: Unit,
        kind: NodeKind,
    ) -> ObjectHandle {
        let object = self.new_event_target(prototype);
        let id = object_id(&object).expect("event targets have ids");
        let params = unit
            .params
            .clone()
            .into_iter()
            .enumerate()
            .map(|(index, param)| self.new_param(context, param, Some((id, index))))
            .collect();
        let unit = Arc::new(Mutex::new(unit));
        lock(&self.audio.context(context).graph).insert(id, unit.clone());
        self.audio.objects.insert(
            id,
            AudioObject::Node(NodeState {
                context,
                class,
                unit,
                params,
                outputs: Vec::new(),
                kind,
            }),
        );
        object
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn new_node(
        &mut self,
        context: u32,
        class: AudioClass,
        prototype: ObjectHandle,
    ) -> ObjectHandle {
        let rate = self.audio.context(context).rate;
        let nyquist = rate as f32 * 0.5;
        let detune = || Param::new(0.0, -153_600.0, 153_600.0);
        let mut mixing = Mixing::default();
        let mut kind = NodeKind::Plain;
        let (dsp, params) = match class {
            AudioClass::Gain => (Dsp::Gain, vec![unbounded(1.0)]),
            AudioClass::BiquadFilter => (
                Dsp::Biquad(web_audio::biquad(rate)),
                vec![
                    Param::new(350.0, 0.0, nyquist),
                    detune(),
                    unbounded(1.0),
                    // forty times the log of the largest float: any more overflows the shelf's amplitude
                    Param::new(0.0, f32::MIN, 40.0 * f32::MAX.log10()),
                ],
            ),
            AudioClass::DynamicsCompressor => {
                mixing.mode = CountMode::ClampedMax;
                (
                    Dsp::Compressor(DynamicsCompressorNode::new(
                        DynamicsCompressorParams::default(),
                        rate,
                    )),
                    vec![
                        Param::new(-24.0, -100.0, 0.0).k_rate(),
                        Param::new(30.0, 0.0, 40.0).k_rate(),
                        Param::new(12.0, 1.0, 20.0).k_rate(),
                        Param::new(0.003, 0.0, 1.0).k_rate(),
                        Param::new(0.25, 0.0, 1.0).k_rate(),
                    ],
                )
            }
            AudioClass::StereoPanner => {
                mixing.mode = CountMode::ClampedMax;
                (
                    Dsp::StereoPanner(StereoPannerNode::new(0.0)),
                    vec![Param::new(0.0, -1.0, 1.0)],
                )
            }
            AudioClass::Panner => {
                mixing.mode = CountMode::ClampedMax;
                (
                    Dsp::Spatial {
                        space: Space::default(),
                        listener: self.listener_params(context),
                        panner: StereoPannerNode::new(0.0),
                    },
                    [0.0, 0.0, 0.0, 1.0, 0.0, 0.0].map(unbounded).to_vec(),
                )
            }
            AudioClass::Analyser => {
                kind = NodeKind::Analyser(AnalyserState {
                    min_db: -100.0,
                    max_db: -30.0,
                    smoothing: 0.8,
                });
                (Dsp::Analyser(AnalyserTap::new(2048)), Vec::new())
            }
            AudioClass::Convolver => {
                mixing.mode = CountMode::ClampedMax;
                kind = NodeKind::Convolver {
                    buffer: None,
                    normalize: true,
                };
                (
                    Dsp::Convolver {
                        node: ConvolverNode::new(),
                        frames: 0,
                        stereo: false,
                    },
                    Vec::new(),
                )
            }
            AudioClass::WaveShaper => {
                kind = NodeKind::WaveShaper {
                    curve_view: None,
                    oversample: WaveShaperOversample::None,
                };
                (
                    Dsp::Shaper {
                        node: WaveShaperNode::new(),
                        curved: false,
                    },
                    Vec::new(),
                )
            }
            AudioClass::Oscillator => {
                kind = NodeKind::Source(SourceState::default());
                (
                    Dsp::Oscillator(Oscillator::new(Wave::named("sine", rate))),
                    vec![Param::new(440.0, -nyquist, nyquist), detune()],
                )
            }
            AudioClass::ConstantSource => {
                kind = NodeKind::Source(SourceState::default());
                (Dsp::Constant(Schedule::default()), vec![unbounded(1.0)])
            }
            _ => {
                kind = NodeKind::Source(SourceState::default());
                (
                    Dsp::Player(Player::default()),
                    vec![unbounded(1.0).k_rate(), unbounded(0.0).k_rate()],
                )
            }
        };
        let mut unit = Unit::new(dsp, params);
        unit.mixing = mixing;
        self.add_node(prototype, context, class, unit, kind)
    }

    fn listener_params(&mut self, context: u32) -> Vec<Param> {
        let listener = self.audio.context(context).listener.clone();
        let listener = object_id(&listener).expect("listeners are event targets");
        let params = self.audio.listener(listener).params.clone();
        params
            .iter()
            .map(|param| {
                let param = object_id(param).expect("params are event targets");
                self.audio.param(param).param.clone()
            })
            .collect()
    }

    fn new_delay_node(
        &mut self,
        context: u32,
        prototype: ObjectHandle,
        max_delay_secs: f64,
    ) -> Result<ObjectHandle, ScriptError> {
        if !max_delay_secs.is_finite() || max_delay_secs <= 0.0 || max_delay_secs >= 180.0 {
            return Err(self.audio_error(
                "NotSupportedError",
                &format!(
                    "The max delay time provided ({max_delay_secs}) is outside the range (0, 180)."
                ),
            ));
        }
        let rate = self.audio.context(context).rate;
        let unit = Unit::new(
            Dsp::Delay(DelayLine::new(max_delay_secs, rate)),
            vec![Param::new(0.0, 0.0, max_delay_secs as f32)],
        );
        Ok(self.add_node(prototype, context, AudioClass::Delay, unit, NodeKind::Plain))
    }

    fn new_channel_node(
        &mut self,
        context: u32,
        class: AudioClass,
        prototype: ObjectHandle,
        ports: Option<u32>,
    ) -> Result<ObjectHandle, ScriptError> {
        let ports = ports.unwrap_or(6);
        let split = class == AudioClass::ChannelSplitter;
        if !(1..=MAX_CHANNELS).contains(&ports) {
            let what = if split { "outputs" } else { "inputs" };
            return Err(self.audio_error(
                "IndexSizeError",
                &format!("The number of {what} provided ({ports}) is outside the range [1, 32]."),
            ));
        }
        let mut unit = Unit::new(if split { Dsp::Splitter } else { Dsp::Merger }, Vec::new());
        unit.mixing.mode = CountMode::Explicit;
        if split {
            unit.outputs = ports as usize;
            unit.mixing.count = ports as usize;
            unit.mixing.speakers = false;
        } else {
            unit.inputs = ports as usize;
            unit.mixing.count = 1;
        }
        Ok(self.add_node(prototype, context, class, unit, NodeKind::Plain))
    }

    fn new_iir_filter(
        &mut self,
        context: u32,
        prototype: ObjectHandle,
        forward: Value,
        back: Value,
    ) -> Result<ObjectHandle, ScriptError> {
        let forward = self.read_sequence(forward)?;
        let back = self.read_sequence(back)?;
        for (name, values) in [("feedforward", &forward), ("feedback", &back)] {
            if !(1..=20).contains(&values.len()) {
                return Err(self.audio_error(
                    "NotSupportedError",
                    &format!(
                        "The number of {name} coefficients provided ({}) is outside the range [1, 20].",
                        values.len()
                    ),
                ));
            }
        }
        if back[0] == 0.0 {
            return Err(self.audio_error(
                "InvalidStateError",
                "First feedback coefficient cannot be zero.",
            ));
        }
        if forward.iter().all(|value| *value == 0.0) {
            return Err(self.audio_error(
                "InvalidStateError",
                "At least one feedforward coefficient must be non-zero.",
            ));
        }
        let unit = Unit::new(Dsp::Iir(Iir::new(&forward, &back)), Vec::new());
        Ok(self.add_node(
            prototype,
            context,
            AudioClass::IirFilter,
            unit,
            NodeKind::Plain,
        ))
    }

    fn read_sequence(&mut self, value: Value) -> Result<Vec<f64>, ScriptError> {
        if is_primitive(&value) {
            return Err(self.type_error("The provided value cannot be converted to a sequence."));
        }
        self.iterate_to_vec(value)?
            .into_iter()
            .map(|value| self.finite(value, "double"))
            .collect()
    }

    fn new_wave(
        &mut self,
        context: u32,
        prototype: ObjectHandle,
        real: Option<Value>,
        imag: Option<Value>,
        normalize: bool,
    ) -> Result<Value, ScriptError> {
        let rate = self.audio.context(context).rate;
        let mut read = |value: Option<Value>| match value {
            None => Ok(None),
            Some(value) => self.read_sequence(value).map(|values| {
                Some(
                    values
                        .into_iter()
                        .map(|value| value as f32)
                        .collect::<Vec<_>>(),
                )
            }),
        };
        let (real, imag) = (read(real)?, read(imag)?);
        let (real, imag) = match (real, imag) {
            (Some(real), Some(imag)) => (real, imag),
            (Some(real), None) => (real.clone(), vec![0.0; real.len()]),
            (None, Some(imag)) => (vec![0.0; imag.len()], imag),
            (None, None) => (vec![0.0; 2], vec![0.0, 1.0]),
        };
        if real.len() != imag.len() {
            return Err(self.audio_error(
                "IndexSizeError",
                &format!(
                    "length of real array ({}) and length of imaginary array ({}) must match.",
                    real.len(),
                    imag.len()
                ),
            ));
        }
        if real.len() < 2 {
            return Err(self.audio_error(
                "IndexSizeError",
                &format!(
                    "The length of the real array provided ({}) is less than the minimum bound (2).",
                    real.len()
                ),
            ));
        }
        let wave = Arc::new(Wave::new(&real, &imag, normalize, rate));
        Ok(Value::Object(
            self.new_audio_object_with(prototype, AudioObject::Wave(wave)),
        ))
    }

    fn new_buffer(
        &mut self,
        prototype: ObjectHandle,
        channels: u32,
        length: u32,
        rate: f64,
    ) -> Result<Value, ScriptError> {
        if !(1..=32).contains(&channels) {
            return Err(self.audio_error(
                "NotSupportedError",
                &format!(
                    "The number of channels provided ({channels}) is outside the range [1, 32]."
                ),
            ));
        }
        if length == 0 {
            return Err(self.audio_error(
                "NotSupportedError",
                "The number of frames provided (0) is less than or equal to the minimum bound (0).",
            ));
        }
        self.check_rate(rate)?;
        self.check_samples(channels, length)?;
        let channels = vec![vec![0.0; length as usize]; channels as usize];
        let state = AudioObject::Buffer(BufferState::new(rate as f32, channels));
        Ok(Value::Object(self.new_audio_object_with(prototype, state)))
    }

    // more than memory would hold ends as an error the page can catch
    fn check_samples(&mut self, channels: u32, length: u32) -> Result<(), ScriptError> {
        if u64::from(channels) * u64::from(length) <= MAX_BUFFER_SAMPLES {
            return Ok(());
        }
        Err(self.audio_error(
            "NotSupportedError",
            &format!("A buffer of {channels} channels of {length} frames is too large."),
        ))
    }

    fn check_rate(&mut self, rate: f64) -> Result<(), ScriptError> {
        if (3000.0..=768_000.0).contains(&rate) {
            return Ok(());
        }
        Err(self.audio_error(
            "NotSupportedError",
            &format!("The sample rate provided ({rate}) is outside the range [3000, 768000]."),
        ))
    }

    fn option(&mut self, options: &Value, key: &str) -> Result<Value, ScriptError> {
        match options {
            Value::Undefined | Value::Null => Ok(Value::Undefined),
            options => self.get_property(options, key),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn construct_worklet_node(
        &mut self,
        context: u32,
        prototype: ObjectHandle,
        name: String,
        options: Value,
    ) -> Result<ObjectHandle, ScriptError> {
        let (tx, event_tx, stop, descs, processor_id) = {
            let ctx = self.audio.context(context);
            let Some(host) = ctx.worklet_host.as_mut() else {
                return Err(self.audio_error(
                    "InvalidStateError",
                    &format!("AudioWorkletProcessor '{name}' is not registered."),
                ));
            };
            let Some(descs) = host.registered.get(&name).cloned() else {
                return Err(self.audio_error(
                    "InvalidStateError",
                    &format!("AudioWorkletProcessor '{name}' is not registered."),
                ));
            };
            let id = host.next_processor_id;
            host.next_processor_id += 1;
            (
                host.tx.clone(),
                host.event_tx.clone(),
                host.stop.clone(),
                descs,
                id,
            )
        };
        let count = |runtime: &mut Self, key: &str| match runtime.option(&options, key)? {
            Value::Undefined => Ok(1),
            value => Ok::<_, ScriptError>(to_u32(runtime.coerce_number(value)?) as usize),
        };
        let inputs = count(self, "numberOfInputs")?;
        let outputs = count(self, "numberOfOutputs")?;
        if inputs == 0 && outputs == 0 {
            return Err(self.audio_error(
                "NotSupportedError",
                "AudioWorkletNode cannot be created: Number of inputs and number of outputs cannot be both zero.",
            ));
        }
        let shape = match self.option(&options, "outputChannelCount")? {
            Value::Undefined if outputs == 1 && inputs == 1 => None,
            Value::Undefined => Some(vec![1; outputs]),
            value => {
                let shape: Vec<usize> = self
                    .read_sequence(value)?
                    .into_iter()
                    .map(|count| to_u32(count) as usize)
                    .collect();
                if shape.len() != outputs {
                    return Err(self.audio_error(
                        "IndexSizeError",
                        "AudioWorkletNode cannot be created: Length of specified 'outputChannelCount' does not match the given number of outputs.",
                    ));
                }
                if shape.iter().any(|count| !(1..=32).contains(count)) {
                    return Err(self.audio_error(
                        "NotSupportedError",
                        "AudioWorkletNode cannot be created: Channel count must be between 1 and 32.",
                    ));
                }
                Some(shape)
            }
        };
        let cloned_opts = if matches!(options, Value::Undefined | Value::Null) {
            CloneValue::Object(Vec::new())
        } else {
            self.clone_payload(&options)?
        };
        let (reply_tx, reply_rx) = channel();
        tx.send(WorkletCommand::CreateProcessor {
            id: processor_id,
            name: name.clone(),
            options: cloned_opts,
            reply: reply_tx,
        })
        .map_err(|_| self.audio_error("InvalidStateError", "AudioWorklet thread is unavailable"))?;
        match reply_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(msg)) => return Err(self.audio_error("InvalidStateError", &msg)),
            Err(_) => {
                return Err(self.audio_error(
                    "InvalidStateError",
                    "AudioWorklet processor creation failed",
                ));
            }
        }
        let param_data = self.option(&options, "parameterData")?;
        let now = self.audio.now(context);
        let mut params = Vec::with_capacity(descs.len());
        for desc in &descs {
            let mut param = Param::new(desc.default_value, desc.min_value, desc.max_value);
            if desc.k_rate {
                param = param.k_rate();
            }
            if !is_primitive(&param_data)
                && let Ok(value) = self.get_property(&param_data, &desc.name)
                && !matches!(value, Value::Undefined)
            {
                param.set(self.finite(value, "float")? as f32, now);
            }
            params.push(param);
        }
        let port = self.new_audio_object(
            AudioClass::WorkletPort,
            AudioObject::WorkletPort(WorkletPortState {
                context,
                processor_id,
                closed: false,
            }),
        );
        let port_id = object_id(&port).expect("worklet port is an event target");
        let params_map = self.new_audio_object(
            AudioClass::ParamMap,
            AudioObject::ParamMap(ParamMapState {
                entries: Vec::new(),
            }),
        );
        let map_id = object_id(&params_map).expect("param maps are event targets");
        let names: Vec<String> = descs.into_iter().map(|desc| desc.name).collect();
        let node_id = Arc::new(AtomicU32::new(0));
        let processor = JsWorkletHandle {
            tx,
            id: processor_id,
            node_id: node_id.clone(),
            names: names.clone(),
            events: event_tx,
            stop,
            stopped: false,
        };
        let mut unit = Unit::new(
            Dsp::Worklet {
                processor: Box::new(processor),
                shape,
                active: true,
            },
            params,
        );
        unit.inputs = inputs;
        unit.outputs = outputs;
        let object = self.add_node(
            prototype,
            context,
            AudioClass::WorkletNode,
            unit,
            NodeKind::Worklet(WorkletNodeState {
                processor_id,
                params_map,
                port,
                port_id,
            }),
        );
        let id = object_id(&object).expect("worklet node is an event target");
        node_id.store(id, Ordering::Release);
        let params = self.audio.node(id).params.clone();
        if let Some(AudioObject::ParamMap(map)) = self.audio.objects.get_mut(&map_id) {
            map.entries = names.into_iter().zip(params).collect();
        }
        Ok(object)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn construct_audio(
        &mut self,
        class: AudioClass,
        arguments: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        let prototype = self.audio_prototype(class, &new_target)?;
        match class {
            AudioClass::Context => self.construct_context(prototype, argument(0)),
            AudioClass::Buffer => {
                let options = argument(0);
                let channels = match self.option(&options, "numberOfChannels")? {
                    Value::Undefined => 1,
                    value => to_u32(self.coerce_number(value)?),
                };
                let required =
                    |runtime: &mut Self, key: &str| match runtime.option(&options, key)? {
                        Value::Undefined => Err(runtime.type_error(format!(
                            "Failed to construct 'AudioBuffer': required member {key} is undefined."
                        ))),
                        value => runtime.coerce_number(value),
                    };
                let length = to_u32(required(self, "length")?);
                let rate = required(self, "sampleRate")?;
                self.new_buffer(prototype, channels, length, rate)
            }
            AudioClass::OfflineContext => self.construct_offline(prototype, &arguments),
            AudioClass::PeriodicWave => {
                let context = self.context_argument(class, &argument(0))?;
                let options = argument(1);
                let mut read = |key: &str| {
                    self.option(&options, key)
                        .map(|value| (!matches!(value, Value::Undefined)).then_some(value))
                };
                let (real, imag) = (read("real")?, read("imag")?);
                let normalize = !self.option(&options, "disableNormalization")?.truthy();
                self.new_wave(context, prototype, real, imag, normalize)
            }
            AudioClass::Gain
            | AudioClass::BufferSource
            | AudioClass::BiquadFilter
            | AudioClass::DynamicsCompressor
            | AudioClass::Delay
            | AudioClass::StereoPanner
            | AudioClass::Panner
            | AudioClass::Analyser
            | AudioClass::Convolver
            | AudioClass::WaveShaper
            | AudioClass::Oscillator
            | AudioClass::ConstantSource
            | AudioClass::IirFilter
            | AudioClass::ChannelSplitter
            | AudioClass::ChannelMerger
            | AudioClass::MediaStreamDestination
            | AudioClass::MediaElementSource
            | AudioClass::MediaStreamSource
            | AudioClass::WorkletNode => {
                let context = self.context_argument(class, &argument(0))?;
                let options = argument(if class == AudioClass::WorkletNode {
                    2
                } else {
                    1
                });
                let object = match class {
                    AudioClass::Delay => {
                        let max_delay = match self.option(&options, "maxDelayTime")? {
                            Value::Undefined => 1.0,
                            value => self.finite(value, "double")?,
                        };
                        self.new_delay_node(context, prototype, max_delay)?
                    }
                    AudioClass::IirFilter => {
                        let forward = self.option(&options, "feedforward")?;
                        let back = self.option(&options, "feedback")?;
                        self.new_iir_filter(context, prototype, forward, back)?
                    }
                    AudioClass::ChannelSplitter | AudioClass::ChannelMerger => {
                        let key = if class == AudioClass::ChannelSplitter {
                            "numberOfOutputs"
                        } else {
                            "numberOfInputs"
                        };
                        let ports = match self.option(&options, key)? {
                            Value::Undefined => None,
                            value => Some(to_u32(self.coerce_number(value)?)),
                        };
                        self.new_channel_node(context, class, prototype, ports)?
                    }
                    AudioClass::MediaStreamDestination => {
                        self.new_media_stream_destination_node(context, prototype)
                    }
                    AudioClass::MediaElementSource => {
                        let element = self.option(&options, "mediaElement")?;
                        self.new_media_element_source(context, prototype, element)?
                    }
                    AudioClass::MediaStreamSource => {
                        const FAILED: &str = "Failed to construct 'MediaStreamAudioSourceNode': ";
                        if arguments.len() < 2 {
                            return Err(self.type_error(format!(
                                "{FAILED}2 arguments required, but only 1 present."
                            )));
                        }
                        let stream = self.option(&options, "mediaStream")?;
                        let source = self.media_stream(&stream);
                        let Some(source) = source else {
                            return Err(self.type_error(if matches!(stream, Value::Undefined) {
                                format!("{FAILED}Failed to read the 'mediaStream' property from 'MediaStreamAudioSourceOptions': Required member is undefined.")
                            } else {
                                format!("{FAILED}Failed to read the 'mediaStream' property from 'MediaStreamAudioSourceOptions': Failed to convert value to 'MediaStream'.")
                            }));
                        };
                        self.new_media_stream_source(context, prototype, source, FAILED)?
                    }
                    AudioClass::WorkletNode => {
                        let name = argument(1);
                        if matches!(name, Value::Undefined) {
                            return Err(self.type_error(
                                "Failed to construct 'AudioWorkletNode': 2 arguments required, but only 1 present.",
                            ));
                        }
                        let name = self.coerce_string(name)?;
                        self.construct_worklet_node(context, prototype, name, options.clone())?
                    }
                    _ => self.new_node(context, class, prototype),
                };
                let node = Value::Object(object);
                for (key, member) in [
                    ("channelCount", AudioMember::SetChannelCount),
                    ("channelCountMode", AudioMember::SetChannelCountMode),
                    (
                        "channelInterpretation",
                        AudioMember::SetChannelInterpretation,
                    ),
                ] {
                    let value = self.enum_option(&options, key, member)?;
                    if !matches!(value, Value::Undefined) {
                        self.call_audio(member, node.clone(), vec![value])?;
                    }
                }
                if class == AudioClass::Oscillator {
                    let wave = self.option(&options, "periodicWave")?;
                    let (member, value) = if matches!(wave, Value::Undefined) {
                        let member = AudioMember::SetOscillatorType;
                        (member, self.enum_option(&options, "type", member)?)
                    } else {
                        (AudioMember::SetPeriodicWave, wave)
                    };
                    if !matches!(value, Value::Undefined) {
                        self.call_audio(member, node.clone(), vec![value])?;
                    }
                }
                if class == AudioClass::Convolver {
                    let disable_norm = self.option(&options, "disableNormalization")?;
                    if !matches!(disable_norm, Value::Undefined) {
                        self.call_audio(
                            AudioMember::SetConvolverNormalize,
                            node.clone(),
                            vec![Value::Bool(!disable_norm.truthy())],
                        )?;
                    }
                    let buf = self.option(&options, "buffer")?;
                    if !matches!(buf, Value::Undefined) {
                        self.call_audio(AudioMember::SetConvolverBuffer, node.clone(), vec![buf])?;
                    }
                    return Ok(node);
                }
                let settings: &[(&str, AudioMember, bool)] = match class {
                    AudioClass::Oscillator => &[
                        ("frequency", AudioMember::NodeParam(class, 0), true),
                        ("detune", AudioMember::NodeParam(class, 1), true),
                    ],
                    AudioClass::ConstantSource => {
                        &[("offset", AudioMember::NodeParam(class, 0), true)]
                    }
                    AudioClass::Gain => {
                        &[("gain", AudioMember::NodeParam(AudioClass::Gain, 0), true)]
                    }
                    AudioClass::BufferSource => &[
                        (
                            "playbackRate",
                            AudioMember::NodeParam(AudioClass::BufferSource, 0),
                            true,
                        ),
                        (
                            "detune",
                            AudioMember::NodeParam(AudioClass::BufferSource, 1),
                            true,
                        ),
                        ("buffer", AudioMember::SetBuffer, false),
                        ("loop", AudioMember::SetLoop, false),
                        ("loopStart", AudioMember::SetLoopStart, false),
                        ("loopEnd", AudioMember::SetLoopEnd, false),
                    ],
                    AudioClass::BiquadFilter => &[
                        ("type", AudioMember::SetBiquadType, false),
                        (
                            "frequency",
                            AudioMember::NodeParam(AudioClass::BiquadFilter, 0),
                            true,
                        ),
                        (
                            "detune",
                            AudioMember::NodeParam(AudioClass::BiquadFilter, 1),
                            true,
                        ),
                        (
                            "Q",
                            AudioMember::NodeParam(AudioClass::BiquadFilter, 2),
                            true,
                        ),
                        (
                            "gain",
                            AudioMember::NodeParam(AudioClass::BiquadFilter, 3),
                            true,
                        ),
                    ],
                    AudioClass::DynamicsCompressor => &[
                        (
                            "threshold",
                            AudioMember::NodeParam(AudioClass::DynamicsCompressor, 0),
                            true,
                        ),
                        (
                            "knee",
                            AudioMember::NodeParam(AudioClass::DynamicsCompressor, 1),
                            true,
                        ),
                        (
                            "ratio",
                            AudioMember::NodeParam(AudioClass::DynamicsCompressor, 2),
                            true,
                        ),
                        (
                            "attack",
                            AudioMember::NodeParam(AudioClass::DynamicsCompressor, 3),
                            true,
                        ),
                        (
                            "release",
                            AudioMember::NodeParam(AudioClass::DynamicsCompressor, 4),
                            true,
                        ),
                    ],
                    AudioClass::Delay => &[(
                        "delayTime",
                        AudioMember::NodeParam(AudioClass::Delay, 0),
                        true,
                    )],
                    AudioClass::StereoPanner => &[(
                        "pan",
                        AudioMember::NodeParam(AudioClass::StereoPanner, 0),
                        true,
                    )],
                    AudioClass::Panner => &[
                        ("panningModel", AudioMember::SetSpatialPanningModel, false),
                        ("distanceModel", AudioMember::SetSpatialDistanceModel, false),
                        ("refDistance", AudioMember::SetSpatialRefDistance, false),
                        ("maxDistance", AudioMember::SetSpatialMaxDistance, false),
                        ("rolloffFactor", AudioMember::SetSpatialRolloffFactor, false),
                        (
                            "coneInnerAngle",
                            AudioMember::SetSpatialConeInnerAngle,
                            false,
                        ),
                        (
                            "coneOuterAngle",
                            AudioMember::SetSpatialConeOuterAngle,
                            false,
                        ),
                        ("coneOuterGain", AudioMember::SetSpatialConeOuterGain, false),
                        (
                            "positionX",
                            AudioMember::NodeParam(AudioClass::Panner, 0),
                            true,
                        ),
                        (
                            "positionY",
                            AudioMember::NodeParam(AudioClass::Panner, 1),
                            true,
                        ),
                        (
                            "positionZ",
                            AudioMember::NodeParam(AudioClass::Panner, 2),
                            true,
                        ),
                        (
                            "orientationX",
                            AudioMember::NodeParam(AudioClass::Panner, 3),
                            true,
                        ),
                        (
                            "orientationY",
                            AudioMember::NodeParam(AudioClass::Panner, 4),
                            true,
                        ),
                        (
                            "orientationZ",
                            AudioMember::NodeParam(AudioClass::Panner, 5),
                            true,
                        ),
                    ],
                    AudioClass::Analyser => &[
                        ("fftSize", AudioMember::SetAnalyserFftSize, false),
                        ("minDecibels", AudioMember::SetAnalyserMinDecibels, false),
                        ("maxDecibels", AudioMember::SetAnalyserMaxDecibels, false),
                        (
                            "smoothingTimeConstant",
                            AudioMember::SetAnalyserSmoothing,
                            false,
                        ),
                    ],
                    AudioClass::WaveShaper => &[
                        ("oversample", AudioMember::SetWaveShaperOversample, false),
                        ("curve", AudioMember::SetWaveShaperCurve, false),
                    ],
                    _ => &[],
                };
                for &(key, member, is_param) in settings {
                    let value = self.enum_option(&options, key, member)?;
                    if matches!(value, Value::Undefined) {
                        continue;
                    }
                    if is_param {
                        let param = self.call_audio(member, node.clone(), Vec::new())?;
                        self.call_audio(AudioMember::SetParamValue, param, vec![value])?;
                    } else {
                        self.call_audio(member, node.clone(), vec![value])?;
                    }
                }
                Ok(node)
            }
            _ => Err(self.type_error(format!(
                "Failed to construct '{}': Illegal constructor",
                class_name(class)
            ))),
        }
    }

    // a constructor throws for an unknown keyword where setting the attribute ignores it
    fn enum_option(
        &mut self,
        options: &Value,
        key: &str,
        member: AudioMember,
    ) -> Result<Value, ScriptError> {
        let value = self.option(options, key)?;
        let (kind, known): (_, &[&str]) = match member {
            _ if matches!(value, Value::Undefined) => return Ok(value),
            AudioMember::SetChannelCountMode => {
                ("ChannelCountMode", &["max", "clamped-max", "explicit"])
            }
            AudioMember::SetChannelInterpretation => {
                ("ChannelInterpretation", &["speakers", "discrete"])
            }
            AudioMember::SetOscillatorType => (
                "OscillatorType",
                &["sine", "square", "sawtooth", "triangle", "custom"],
            ),
            AudioMember::SetBiquadType => (
                "BiquadFilterType",
                &[
                    "lowpass",
                    "highpass",
                    "bandpass",
                    "lowshelf",
                    "highshelf",
                    "peaking",
                    "notch",
                    "allpass",
                ],
            ),
            AudioMember::SetSpatialPanningModel => ("PanningModelType", &["equalpower", "HRTF"]),
            AudioMember::SetSpatialDistanceModel => {
                ("DistanceModelType", &["linear", "inverse", "exponential"])
            }
            AudioMember::SetWaveShaperOversample => ("OverSampleType", &["none", "2x", "4x"]),
            _ => return Ok(value),
        };
        let name = self.coerce_string(value)?;
        if !known.contains(&name.as_str()) {
            return Err(self.type_error(format!(
                "The provided value '{name}' is not a valid enum value of type {kind}."
            )));
        }
        Ok(Value::String(name.into()))
    }

    fn context_argument(&mut self, class: AudioClass, value: &Value) -> Result<u32, ScriptError> {
        let wanted = match class {
            AudioClass::MediaStreamDestination
            | AudioClass::MediaElementSource
            | AudioClass::MediaStreamSource => AudioClass::Context,
            _ => AudioClass::BaseContext,
        };
        audio_id(value)
            .filter(|id| {
                self.audio
                    .get(*id)
                    .is_some_and(|object| inherits(object.class(), wanted))
            })
            .ok_or_else(|| {
                self.type_error(format!(
                    "Failed to construct '{}': parameter 1 is not of type '{}'.",
                    class_name(class),
                    class_name(wanted)
                ))
            })
    }

    fn construct_context(
        &mut self,
        prototype: ObjectHandle,
        options: Value,
    ) -> Result<Value, ScriptError> {
        let rate = match self.option(&options, "sampleRate")? {
            Value::Undefined => None,
            value => Some(self.finite(value, "float")?),
        };
        if let Some(rate) = rate {
            self.check_rate(rate)?;
        }
        const FAILED: &str = "Failed to construct 'AudioContext': ";
        let base_latency = match self.option(&options, "latencyHint")? {
            Value::Undefined => 0.01,
            Value::Number(hint) if hint.is_finite() => hint.max(0.01),
            hint => match self.coerce_string(hint)?.as_str() {
                "interactive" | "balanced" => 0.01,
                "playback" => 0.02,
                other => {
                    return Err(self.type_error(format!(
                        "{FAILED}Failed to read the 'latencyHint' property from 'AudioContextOptions': The provided value '{other}' is not a valid enum value of type AudioContextLatencyCategory."
                    )));
                }
            },
        };
        let silent = match self.option(&options, "sinkId")? {
            sink if is_primitive(&sink) => false,
            sink => {
                let failed = format!(
                    "{FAILED}Failed to read the 'sinkId' property from 'AudioContextOptions': "
                );
                self.check_sink_type(&sink, &failed)?;
                true
            }
        };
        let render = AudioRender::default();
        render.set_waker(self.audio.waker.clone());
        render.set_muted(self.audio.muted || silent);
        let output = self.audio.open(rate.map(|rate| rate as u32), &render);
        let rate = output.sample_rate();
        render.set_sample_rate(rate);
        let object = self.insert_context(prototype, rate, render.clone(), None);
        let id = object_id(&object).expect("contexts are event targets");
        let context = self.audio.context(id);
        context.output = Some(output);
        context.state = "running";
        context.base_latency = base_latency;
        render.set_running(true);
        // a context plays until it is closed, whether or not script still holds it
        self.held_targets.insert(id, object.clone());
        if silent {
            let sink = self.new_audio_object(AudioClass::SinkInfo, AudioObject::SinkInfo);
            self.audio.context(id).sink = Some(sink);
        }
        Ok(Value::Object(object))
    }

    fn check_sink_type(&mut self, options: &Value, failed: &str) -> Result<(), ScriptError> {
        let failed =
            format!("{failed}Failed to read the 'type' property from 'AudioSinkOptions': ");
        let reason = match self.option(options, "type")? {
            Value::Undefined => "Required member is undefined.".to_string(),
            kind => match self.coerce_string(kind)?.as_str() {
                "none" => return Ok(()),
                other => format!(
                    "The provided value '{other}' is not a valid enum value of type AudioSinkType."
                ),
            },
        };
        Err(self.type_error(format!("{failed}{reason}")))
    }

    fn set_sink(&mut self, id: u32, arguments: &[Value]) -> Result<(), ScriptError> {
        const FAILED: &str = "Failed to execute 'setSinkId' on 'AudioContext': ";
        let Some(sink) = arguments.first() else {
            return Err(
                self.type_error(format!("{FAILED}1 argument required, but only 0 present."))
            );
        };
        let silent = match sink {
            Value::Undefined | Value::Null => true,
            sink => !is_primitive(sink),
        };
        if silent {
            self.check_sink_type(sink, FAILED)?;
        }
        let device = if silent {
            String::new()
        } else {
            self.coerce_string(sink.clone())?
        };
        if self.audio.context(id).state == "closed" {
            return Err(self.audio_error(
                "InvalidStateError",
                "Cannot proceed setSinkId on a closed AudioContext.",
            ));
        }
        if !device.is_empty() {
            return Err(self.audio_error(
                "NotFoundError",
                &format!("AudioContext.setSinkId(): failed: the device {device} is not found."),
            ));
        }
        let sink =
            silent.then(|| self.new_audio_object(AudioClass::SinkInfo, AudioObject::SinkInfo));
        let muted = self.audio.muted || silent;
        let context = self.audio.context(id);
        context.sink = sink;
        context.render.set_muted(muted);
        self.schedule_native_task(Native::AudioEvent(id, "sinkchange"));
        Ok(())
    }

    fn insert_context(
        &mut self,
        prototype: ObjectHandle,
        rate: u32,
        render: AudioRender,
        offline: Option<Box<Offline>>,
    ) -> ObjectHandle {
        let object = self.new_event_target(prototype);
        let id = object_id(&object).expect("event targets have ids");
        let prototype = self.intrinsics.audio.prototype(AudioClass::Destination);
        let destination = self.new_event_target(prototype);
        let destination_id = object_id(&destination).expect("event targets have ids");
        let mut unit = Unit::new(Dsp::Pass, Vec::new());
        unit.mixing.mode = CountMode::Explicit;
        if let Some(offline) = &offline {
            unit.mixing.count = offline.channels;
        }
        let unit = Arc::new(Mutex::new(unit));
        let mut graph = Graph::new(destination_id, rate);
        graph.insert(destination_id, unit.clone());
        self.audio.objects.insert(
            destination_id,
            AudioObject::Node(NodeState {
                context: id,
                class: AudioClass::Destination,
                unit,
                params: Vec::new(),
                outputs: Vec::new(),
                kind: NodeKind::Plain,
            }),
        );
        let worklet = self.new_audio_object(AudioClass::Worklet, AudioObject::Worklet(id));
        let params = [0.0, 0.0, 0.0, 0.0, 0.0, -1.0, 0.0, 1.0, 0.0]
            .map(|value| self.new_param(id, unbounded(value), None))
            .to_vec();
        let listener = self.new_audio_object(
            AudioClass::Listener,
            AudioObject::Listener(ListenerState { params }),
        );
        let graph = Arc::new(Mutex::new(graph));
        render.set_nodes(graph.clone());
        self.audio.objects.insert(
            id,
            AudioObject::Context(ContextState {
                rate,
                render,
                output: None,
                state: "suspended",
                destination,
                worklet,
                listener,
                playing: Vec::new(),
                graph,
                worklet_host: None,
                offline,
                sink: None,
                base_latency: 0.01,
            }),
        );
        object
    }

    fn construct_offline(
        &mut self,
        prototype: ObjectHandle,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        let (channels, length, rate) = if arguments.len() == 1 {
            let options = argument(0);
            let mut read = |key: &str| self.option(&options, key);
            (
                match read("numberOfChannels")? {
                    Value::Undefined => Value::Number(1.0),
                    value => value,
                },
                read("length")?,
                read("sampleRate")?,
            )
        } else {
            (argument(0), argument(1), argument(2))
        };
        if matches!(length, Value::Undefined) || matches!(rate, Value::Undefined) {
            return Err(self.type_error(
                "Failed to construct 'OfflineAudioContext': a length and a sampleRate are required.",
            ));
        }
        let channels = to_u32(self.coerce_number(channels)?);
        let length = to_u32(self.coerce_number(length)?);
        let rate = self.finite(rate, "float")?;
        if !(1..=MAX_CHANNELS).contains(&channels) {
            return Err(self.audio_error(
                "NotSupportedError",
                &format!(
                    "The number of channels provided ({channels}) is outside the range [1, 32]."
                ),
            ));
        }
        if length == 0 {
            return Err(self.audio_error(
                "NotSupportedError",
                "The number of frames provided (0) is less than the minimum bound (1).",
            ));
        }
        self.check_rate(rate)?;
        self.check_samples(channels, length)?;
        let offline = Box::new(Offline {
            channels: channels as usize,
            length: length as usize,
            started: false,
            promise: None,
            suspends: BTreeMap::new(),
            pcm: Vec::new(),
            awaited: Arc::default(),
            answered: None,
            processing: None,
        });
        let render = AudioRender::default();
        render.set_sample_rate(rate as u32);
        Ok(Value::Object(self.insert_context(
            prototype,
            rate as u32,
            render,
            Some(offline),
        )))
    }

    fn start_rendering(&mut self, id: u32) -> Value {
        let offline = self.audio.offline(id);
        if offline.started {
            return self.offline_refusal("cannot call startRendering more than once");
        }
        let promise = Self::pending_promise();
        offline.started = true;
        offline.promise = Some(promise.clone());
        // the context lives until its frames are done, whether or not script still holds it
        if let Some(object) = self.live_target(id) {
            self.held_targets.insert(id, object);
        }
        self.render_offline(id);
        Value::Promise(promise)
    }

    fn offline_refusal(&mut self, message: &str) -> Value {
        Value::Promise(self.rejected_promise_value(dom_exception("InvalidStateError", message)))
    }

    // renders on a thread up to the next suspension or the end
    fn render_offline(&mut self, id: u32) {
        let context = self.audio.context(id);
        context.state = "running";
        let graph = context.graph.clone();
        let offline = self.audio.offline(id);
        let channels = offline.channels;
        let awaited = offline.awaited.clone();
        let (answered, answers) = channel();
        offline.answered = Some(answered);
        let done = offline.pcm.len() / channels;
        let until = offline
            .suspends
            .range(done as u64..)
            .next()
            .map_or(offline.length, |(&frame, _)| frame as usize);
        self.schedule_native_task(Native::AudioEvent(id, "statechange"));
        let sender = self.audio.rendered.get_or_insert_with(channel).0.clone();
        let waker = self.audio.waker.clone();
        let render = move || {
            let mut pcm = vec![0.0; (until - done) * channels];
            let mut ended = Vec::new();
            for piece in pcm.chunks_mut(web_audio::QUANTUM * channels) {
                lock(&graph).render(piece, channels, &mut ended);
                // the graph stays unlocked meanwhile, as the page may rewire it
                for _ in 0..awaited.swap(0, Ordering::Acquire) {
                    if answers.recv().is_err() {
                        return;
                    }
                }
            }
            let _ = sender.send(Rendered {
                context: id,
                pcm,
                ended,
            });
            if let Some(waker) = waker {
                waker();
            }
        };
        let spawned = std::thread::Builder::new()
            .name("ceri-audio-offline".to_string())
            .spawn(render);
        if spawned.is_err() {
            self.held_targets.remove(&id);
            if let Some(promise) = self.audio.offline(id).promise.take() {
                let error = dom_exception("InvalidStateError", "Unable to start rendering");
                self.settle_promise(&promise, PromiseOutcome::Rejected(error));
            }
        }
    }

    fn suspend_offline(&mut self, id: u32, time: Value) -> Result<Value, ScriptError> {
        let time = self.finite(time, "double")?;
        let context = self.audio.context(id);
        let rate = f64::from(context.rate);
        let now = lock(&context.graph).frame();
        let offline = self.audio.offline(id);
        let quantum = web_audio::QUANTUM as f64;
        let frame = ((time * rate / quantum).ceil() * quantum).max(0.0) as u64;
        let refusal = if time < 0.0 {
            format!("negative suspend time ({time}) is not allowed")
        } else if frame >= offline.length as u64 {
            format!(
                "cannot schedule a suspend at frame {frame} because it is greater than or equal to the total render duration of {} frames",
                offline.length
            )
        } else if frame < now || (frame == now && offline.started) {
            format!(
                "suspend(time) failed to suspend at frame {frame} because it is earlier than the current frame of {now}"
            )
        } else if let Entry::Vacant(slot) = offline.suspends.entry(frame) {
            let promise = Self::pending_promise();
            slot.insert(promise.clone());
            return Ok(Value::Promise(promise));
        } else {
            format!("cannot schedule more than one suspend at frame {frame}")
        };
        Ok(self.offline_refusal(&refusal))
    }

    fn resume_offline(&mut self, id: u32) -> Value {
        if !self.audio.offline(id).started {
            return self.offline_refusal("cannot resume an offline context that has not started");
        }
        match self.audio.context(id).state {
            "closed" => return self.offline_refusal("cannot resume a closed offline context"),
            "suspended" => self.render_offline(id),
            _ => {}
        }
        Value::Promise(self.fulfilled_promise(Value::Undefined))
    }

    fn finish_rendering(&mut self, rendered: Rendered) -> Result<(), ScriptError> {
        let id = rendered.context;
        for source in rendered.ended {
            self.finish_source(source)?;
        }
        let Some(AudioObject::Context(context)) = self.audio.objects.get_mut(&id) else {
            return Ok(());
        };
        let rate = context.rate;
        let Some(offline) = context.offline.as_mut() else {
            return Ok(());
        };
        offline.pcm.extend_from_slice(&rendered.pcm);
        let frame = offline.pcm.len() / offline.channels;
        if frame < offline.length {
            let promise = offline.suspends.remove(&(frame as u64));
            context.state = "suspended";
            self.schedule_native_task(Native::AudioEvent(id, "statechange"));
            if let Some(promise) = promise {
                self.settle_promise(&promise, PromiseOutcome::Fulfilled(Value::Undefined));
            }
            return Ok(());
        }
        let pcm = std::mem::take(&mut offline.pcm);
        let count = offline.channels;
        let channels = (0..count)
            .map(|channel| pcm.iter().skip(channel).step_by(count).copied().collect())
            .collect();
        let promise = offline.promise.take();
        let _target = self.live_target(id);
        self.close_context(id);
        self.schedule_native_task(Native::AudioEvent(id, "statechange"));
        let state = AudioObject::Buffer(BufferState::new(rate as f32, channels));
        let buffer = Value::Object(self.new_audio_object(AudioClass::Buffer, state));
        if let Some(promise) = promise {
            self.settle_promise(&promise, PromiseOutcome::Fulfilled(buffer.clone()));
        }
        let event = self.new_event(
            "OfflineAudioCompletionEvent",
            "complete".to_string(),
            false,
            false,
            false,
            true,
        );
        event.set_field("renderedBuffer", buffer);
        self.dispatch(&event, events::ListenerTarget::Object(id))?;
        Ok(())
    }

    fn close_context(&mut self, id: u32) {
        let context = self.audio.context(id);
        context.output = None;
        context.state = "closed";
        context.worklet_host = None;
        let render = context.render.clone();
        let graph = context.graph.clone();
        let playing = std::mem::take(&mut context.playing);
        self.release_captures(&render);
        render.set_running(false);
        lock(&graph).clear();
        for source in playing {
            if self.audio.objects.contains_key(&source) {
                self.audio.source(source).playing = false;
            }
            self.held_targets.remove(&source);
        }
        self.release_stream_sources();
        self.held_targets.remove(&id);
        for (node, object) in &self.audio.objects {
            if let AudioObject::Node(state) = object
                && state.context == id
                && matches!(state.kind, NodeKind::Script(_))
            {
                self.held_targets.remove(node);
            }
        }
    }

    pub(super) fn deliver_audio_event(
        &mut self,
        id: u32,
        name: &str,
    ) -> Result<Value, ScriptError> {
        let event = self.new_event("Event", name.to_string(), false, false, false, true);
        self.dispatch(&event, events::ListenerTarget::Object(id))?;
        Ok(Value::Undefined)
    }

    fn change_context(&mut self, id: u32, member: AudioMember) -> Value {
        let (verb, next) = match member {
            AudioMember::Resume => ("resume", "running"),
            AudioMember::Suspend => ("suspend", "suspended"),
            _ => ("close", "closed"),
        };
        let current = self.audio.context(id).state;
        if current == "closed" {
            let error = dom_exception(
                "InvalidStateError",
                &format!("Cannot {verb} a closed AudioContext."),
            );
            return Value::Promise(self.rejected_promise_value(error));
        }
        if current != next {
            if next == "closed" {
                self.close_context(id);
            } else {
                let rate = self.audio.context(id).rate;
                let render = self.audio.context(id).render.clone();
                let output = (next == "running").then(|| self.audio.open(Some(rate), &render));
                let context = self.audio.context(id);
                context.output = output;
                context.state = next;
                render.set_running(next == "running");
            }
            self.schedule_native_task(Native::AudioEvent(id, "statechange"));
        }
        Value::Promise(self.fulfilled_promise(Value::Undefined))
    }

    // hands a started source to the graph once it has what it plays
    fn launch(&mut self, id: u32) {
        let node = self.audio.node(id);
        let (context, unit) = (node.context, node.unit.clone());
        let plays_buffer = node.class == AudioClass::BufferSource;
        let source = self.audio.source(id);
        let (Some((when, offset, duration)), false) = (source.start, source.playing) else {
            return;
        };
        let buffer = source.buffer.clone();
        if (plays_buffer && buffer.is_none()) || self.audio.context(context).state == "closed" {
            return;
        }
        if let Some(buffer) = buffer {
            let buffer = object_id(&buffer).expect("buffers are event targets");
            let buffer = self.audio.buffer(buffer);
            for channel in 0..buffer.channels.len() {
                buffer.sync(channel);
            }
            if let Dsp::Player(player) = &mut lock(&unit).dsp {
                player.channels.clone_from(&buffer.channels);
                player.buffer_rate = f64::from(buffer.rate);
                player.offset = offset;
                player.duration = duration;
            }
        }
        if let Some(schedule) = lock(&unit).schedule() {
            schedule.start = Some(when);
        }
        self.audio.source(id).playing = true;
        let context = self.audio.context(context);
        context.playing.push(id);
        lock(&context.graph).touch();
        // a playing source sounds to its end even when script lets go of it
        if let Some(object) = self.live_target(id) {
            self.held_targets.insert(id, object);
        }
    }

    fn finish_source(&mut self, id: u32) -> Result<(), ScriptError> {
        let Some(AudioObject::Node(NodeState {
            context,
            kind: NodeKind::Source(source),
            ..
        })) = self.audio.objects.get_mut(&id)
        else {
            return Ok(());
        };
        source.playing = false;
        let context = *context;
        if let Some(AudioObject::Context(context)) = self.audio.objects.get_mut(&context) {
            context.playing.retain(|playing| *playing != id);
        }
        let event = self.new_event("Event", "ended".to_string(), false, false, false, true);
        self.dispatch(&event, events::ListenerTarget::Object(id))?;
        self.held_targets.remove(&id);
        Ok(())
    }

    pub(super) fn pump_audio(&mut self) -> Result<usize, ScriptError> {
        let mut processed = 0;
        let worklet_events: Vec<(u32, WorkletEvent)> = self
            .audio
            .objects
            .iter()
            .filter_map(|(&ctx_id, obj)| match obj {
                AudioObject::Context(ctx) => ctx.worklet_host.as_ref().map(|host| {
                    host.event_rx
                        .try_iter()
                        .map(|ev| (ctx_id, ev))
                        .collect::<Vec<_>>()
                }),
                _ => None,
            })
            .flatten()
            .collect();
        for (ctx_id, ev) in worklet_events {
            processed += 1;
            match ev {
                WorkletEvent::PortMessage {
                    processor_id,
                    message,
                } => {
                    let port_id = self.audio.objects.values().find_map(|obj| match obj {
                        AudioObject::Node(NodeState {
                            context,
                            kind: NodeKind::Worklet(w),
                            ..
                        }) if *context == ctx_id && w.processor_id == processor_id => {
                            Some(w.port_id)
                        }
                        _ => None,
                    });
                    if let Some(port_id) = port_id
                        && let Ok(val) = message.into_value()
                    {
                        let fields = events::HostEventFields {
                            value: Some(val),
                            origin: Some(String::new()),
                            source: Some(Value::Null),
                            ..events::HostEventFields::default()
                        };
                        self.fire(events::ListenerTarget::Object(port_id), "message", fields)?;
                    }
                }
                WorkletEvent::ProcessorError { node_id, message } => {
                    let fields = events::HostEventFields {
                        message: Some(message),
                        ..events::HostEventFields::default()
                    };
                    self.fire(
                        events::ListenerTarget::Object(node_id),
                        "processorerror",
                        fields,
                    )?;
                }
            }
        }
        let finished: Vec<Decoded> = self
            .audio
            .finished
            .as_ref()
            .map(|(_, receiver)| receiver.try_iter().collect())
            .unwrap_or_default();
        for (key, channels) in finished {
            let Some(index) = self.audio.decodes.iter().position(|each| each.key == key) else {
                continue;
            };
            let decoding = self.audio.decodes.remove(index);
            processed += 1;
            let (callback, outcome) = match channels {
                Some(channels) => {
                    let state =
                        AudioObject::Buffer(BufferState::new(decoding.rate as f32, channels));
                    let buffer = Value::Object(self.new_audio_object(AudioClass::Buffer, state));
                    (decoding.success, PromiseOutcome::Fulfilled(buffer))
                }
                None => {
                    let error = dom_exception("EncodingError", "Unable to decode audio data");
                    (decoding.failure, PromiseOutcome::Rejected(error))
                }
            };
            if is_callable(&callback) {
                let value = match &outcome {
                    PromiseOutcome::Fulfilled(value) | PromiseOutcome::Rejected(value) => {
                        value.clone()
                    }
                    PromiseOutcome::Pending => Value::Undefined,
                };
                self.schedule_callback(callback, vec![value]);
            }
            self.settle_promise(&decoding.promise, outcome);
        }
        let ended: Vec<u32> = self
            .audio
            .objects
            .values()
            .filter_map(|object| match object {
                AudioObject::Context(context) if context.offline.is_none() => {
                    Some(context.render.take_ended())
                }
                _ => None,
            })
            .flatten()
            .collect();
        for id in ended {
            processed += 1;
            self.finish_source(id)?;
        }
        processed += self.pump_script_processors()?;
        let rendered: Vec<Rendered> = self
            .audio
            .rendered
            .as_ref()
            .map(|(_, receiver)| receiver.try_iter().collect())
            .unwrap_or_default();
        for rendered in rendered {
            processed += 1;
            self.finish_rendering(rendered)?;
        }
        // a channel's view goes once script lets go of it, so samples are not held twice
        for object in self.audio.objects.values_mut() {
            let AudioObject::Buffer(buffer) = object else {
                continue;
            };
            for channel in 0..buffer.views.len() {
                let unused = buffer.views[channel].as_ref().is_some_and(|view| {
                    Rc::strong_count(view) == 1 && Rc::strong_count(&view.borrow().buffer) == 1
                });
                if unused {
                    buffer.sync(channel);
                    buffer.views[channel] = None;
                }
            }
        }
        Ok(processed)
    }

    fn decode_audio(&mut self, id: u32, arguments: &[Value]) -> Value {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        let Value::Bytes(bytes) = argument(0) else {
            let error = self.make_error(
                "TypeError",
                "Failed to execute 'decodeAudioData' on 'BaseAudioContext': parameter 1 is not of type 'ArrayBuffer'.",
            );
            return Value::Promise(self.rejected_promise_value(error));
        };
        if self.is_shared_buffer(&bytes) {
            let error = self.make_error("TypeError", "decodeAudioData requires an ArrayBuffer");
            return Value::Promise(self.rejected_promise_value(error));
        }
        if bytes.borrow().detached
            || bytes.borrow().wasm.is_some()
            || self.is_immutable_buffer(&bytes)
        {
            let error = dom_exception("DataCloneError", "Cannot detach the audio buffer");
            let failure = argument(2);
            if is_callable(&failure) {
                self.schedule_callback(failure, vec![error.clone()]);
            }
            return Value::Promise(self.rejected_promise_value(error));
        }
        let bytes = bytes.borrow_mut().detach();
        let decoder = self.media.decoder.clone();
        let rate = self.audio.context(id).rate;
        self.audio.next_decode += 1;
        let key = self.audio.next_decode;
        let sender = self.audio.finished.get_or_insert_with(channel).0.clone();
        let waker = self.audio.waker.clone();
        let promise = Self::pending_promise();
        let spawned = std::thread::Builder::new()
            .name("ceri-audio-decode".to_string())
            .spawn(move || {
                let _ = sender.send((key, decode(bytes, rate, decoder.as_deref())));
                if let Some(waker) = waker {
                    waker();
                }
            });
        if spawned.is_err() {
            let error = dom_exception("EncodingError", "Unable to decode audio data");
            self.settle_promise(&promise, PromiseOutcome::Rejected(error));
        } else {
            self.audio.decodes.push(Decoding {
                key,
                promise: promise.clone(),
                success: argument(1),
                failure: argument(2),
                rate,
            });
        }
        Value::Promise(promise)
    }

    fn connect_audio(&mut self, id: u32, arguments: &[Value]) -> Result<Value, ScriptError> {
        let target = arguments.first().cloned().unwrap_or(Value::Undefined);
        let target_id = audio_id(&target).filter(|target| {
            matches!(
                self.audio.get(*target),
                Some(AudioObject::Node(_) | AudioObject::Param(_))
            )
        });
        let Some(target_id) = target_id else {
            return Err(self.type_error(
                "Failed to execute 'connect' on 'AudioNode': parameter 1 is not of type 'AudioNode'.",
            ));
        };
        let param = match self.audio.get(target_id) {
            Some(AudioObject::Param(param)) => Some(param.owner),
            _ => None,
        };
        let (to, param) = match param {
            None => (target_id, None),
            Some(Some((node, index))) => (node, Some(index)),
            Some(None) => {
                return Err(self.audio_error(
                    "NotSupportedError",
                    "Connecting a node to an AudioListener's AudioParam is not supported.",
                ));
            }
        };
        let output = self.port_argument(id, arguments.get(1), true)?;
        let sink = match param {
            Some(index) => Sink::Param(index),
            None => Sink::Input(self.port_argument(to, arguments.get(2), false)?),
        };
        let context = self.audio.node(id).context;
        // the owner of a param may be gone while script still holds the param
        let Some(holder) = self.live_target(to) else {
            return Ok(Value::Undefined);
        };
        if self.audio.node(to).context != context {
            return Err(self.audio_error(
                "InvalidAccessError",
                "cannot connect to an AudioNode belonging to a different audio context.",
            ));
        }
        if let NodeKind::Script(script) = &self.audio.node(id).kind
            && script.output.is_none()
        {
            return Err(self.audio_error(
                "InvalidAccessError",
                "Failed to execute 'connect' on 'AudioNode': cannot connect a ScriptProcessorNode with 0 output channels to any destination node.",
            ));
        }
        let edge = Edge { output, to, sink };
        let node = self.audio.node(id);
        if !node.outputs.iter().any(|link| link.edge == edge) {
            node.outputs.push(Link {
                edge,
                target: holder,
            });
            // a connected script processor hears events whether or not script still holds it
            if matches!(node.kind, NodeKind::Script(_))
                && let Some(object) = self.live_target(id)
            {
                self.held_targets.insert(id, object);
            }
            lock(&self.audio.context(context).graph).connect(id, edge);
        }
        Ok(if param.is_some() {
            Value::Undefined
        } else {
            target
        })
    }

    fn node_outputs(&mut self, id: u32) -> usize {
        match self.audio.node(id).class {
            AudioClass::Destination => 0,
            _ => lock(&self.audio.unit(id)).outputs,
        }
    }

    // an output or input number in connect() and disconnect(), 0 when left out
    fn port_argument(
        &mut self,
        id: u32,
        argument: Option<&Value>,
        output: bool,
    ) -> Result<usize, ScriptError> {
        let index = match argument {
            None | Some(Value::Undefined) => 0,
            Some(value) => to_u32(self.coerce_number(value.clone())?) as usize,
        };
        let (what, count) = if output {
            ("output", self.node_outputs(id))
        } else {
            ("input", lock(&self.audio.unit(id)).inputs)
        };
        if index >= count {
            return Err(self.audio_error(
                "IndexSizeError",
                &format!("{what} index ({index}) exceeds number of {what}s ({count})."),
            ));
        }
        Ok(index)
    }

    fn disconnect_audio(&mut self, id: u32, arguments: &[Value]) -> Result<(), ScriptError> {
        let context = self.audio.node(id).context;
        let argument = arguments
            .first()
            .filter(|value| !matches!(value, Value::Undefined));
        let target = argument
            .and_then(audio_id)
            .and_then(|target| match self.audio.get(target) {
                Some(AudioObject::Node(_)) => Some((target, None)),
                Some(AudioObject::Param(param)) => {
                    param.owner.map(|(node, index)| (node, Some(index)))
                }
                _ => None,
            });
        let output = match if target.is_some() {
            arguments.get(1)
        } else {
            argument
        } {
            None => None,
            output => Some(self.port_argument(id, output, true)?),
        };
        let input = match (target, arguments.get(2)) {
            (Some((to, None)), input @ Some(_)) => Some(self.port_argument(to, input, false)?),
            _ => None,
        };
        let cut = |edge: &Edge| {
            output.is_none_or(|output| edge.output == output)
                && target.is_none_or(|(to, param)| {
                    edge.to == to
                        && match (edge.sink, param) {
                            (Sink::Param(index), Some(param)) => index == param,
                            (Sink::Input(index), None) => input.is_none_or(|input| index == input),
                            _ => false,
                        }
                })
        };
        let outputs = &mut self.audio.node(id).outputs;
        let before = outputs.len();
        outputs.retain(|link| !cut(&link.edge));
        if target.is_some() && outputs.len() == before {
            return Err(self.audio_error(
                "InvalidAccessError",
                "the given destination is not connected.",
            ));
        }
        let node = self.audio.node(id);
        if matches!(node.kind, NodeKind::Script(_)) && node.outputs.is_empty() {
            self.held_targets.remove(&id);
        }
        lock(&self.audio.context(context).graph).disconnect(id, cut);
        Ok(())
    }

    fn float32_argument(
        &mut self,
        value: Value,
        method: &str,
    ) -> Result<TypedArrayHandle, ScriptError> {
        match value {
            Value::TypedArray(array) if array.borrow().kind == ElementKind::Float32 => Ok(array),
            _ => Err(self.type_error(format!(
                "Failed to execute '{method}' on 'AudioBuffer': parameter 1 is not of type 'Float32Array'."
            ))),
        }
    }

    fn channel_index(&mut self, id: u32, value: Value) -> Result<usize, ScriptError> {
        let channel = to_u32(self.coerce_number(value)?);
        let channels = self.audio.buffer(id).channels.len();
        if channel as usize >= channels {
            return Err(self.audio_error(
                "IndexSizeError",
                &format!(
                    "The channel index provided ({channel}) is outside the range [0, {channels})."
                ),
            ));
        }
        Ok(channel as usize)
    }

    fn start_index(&mut self, id: u32, value: Value) -> Result<usize, ScriptError> {
        let start = match value {
            Value::Undefined => 0,
            value => to_u32(self.coerce_number(value)?),
        };
        let length = self.audio.buffer(id).length;
        if start as usize > length {
            return Err(self.audio_error(
                "IndexSizeError",
                &format!("The bufferOffset provided ({start}) is greater than the buffer length ({length})."),
            ));
        }
        Ok(start as usize)
    }

    fn new_media_element_source(
        &mut self,
        context: u32,
        prototype: ObjectHandle,
        element: Value,
    ) -> Result<ObjectHandle, ScriptError> {
        let element = match element {
            Value::Element(element) if self.is_media_element(element.id) => element,
            _ => {
                return Err(self.type_error(
                    "Failed to create a 'MediaElementAudioSourceNode': the element is not of type 'HTMLMediaElement'.",
                ));
            }
        };
        let node = element.id;
        if self.is_captured(node) {
            return Err(self.audio_error(
                "InvalidStateError",
                "The media element is already connected to a different MediaElementAudioSourceNode.",
            ));
        }
        let state = self.audio.context(context);
        let (render, rate) = (state.render.clone(), state.rate);
        let object = self.add_node(
            prototype,
            context,
            AudioClass::MediaElementSource,
            Unit::new(Dsp::Media(None), Vec::new()),
            NodeKind::MediaElement(element),
        );
        let id = object_id(&object).expect("audio nodes are event targets");
        let capture = Capture {
            node: Some(object.clone()),
            render,
            rate,
            unit: self.audio.unit(id),
        };
        self.capture_media(node, capture);
        Ok(object)
    }

    fn new_script_processor(
        &mut self,
        context: u32,
        arguments: &[Value],
    ) -> Result<ObjectHandle, ScriptError> {
        let mut read = |index: usize, default: u32| match arguments.get(index) {
            None | Some(Value::Undefined) => Ok(default),
            Some(value) => self.coerce_number(value.clone()).map(to_u32),
        };
        let (size, inputs, outputs) = (read(0, 0)?, read(1, 2)?, read(2, 2)?);
        let refusal = if size != 0 && !(size.is_power_of_two() && (256..=16384).contains(&size)) {
            format!("buffer size ({size}) must be 0 or a power of two between 256 and 16384.")
        } else if inputs == 0 && outputs == 0 {
            "number of input channels and output channels cannot both be zero.".to_string()
        } else if inputs > MAX_CHANNELS {
            format!("number of input channels ({inputs}) exceeds maximum ({MAX_CHANNELS}).")
        } else if outputs > MAX_CHANNELS {
            format!("number of output channels ({outputs}) exceeds maximum ({MAX_CHANNELS}).")
        } else {
            String::new()
        };
        if !refusal.is_empty() {
            return Err(self.audio_error(
                "IndexSizeError",
                &format!(
                    "Failed to execute 'createScriptProcessor' on 'BaseAudioContext': {refusal}"
                ),
            ));
        }
        let state = self.audio.context(context);
        let rate = state.rate as f32;
        let awaited = state
            .offline
            .as_ref()
            .map(|offline| offline.awaited.clone());
        let size = match (size, &awaited) {
            (0, Some(_)) => 256,
            (0, None) => 2048,
            (size, _) => size as usize,
        };
        let (inputs, outputs) = (inputs as usize, outputs as usize);
        let mut make = |channels: usize| {
            (channels > 0).then(|| {
                let buffer = BufferState::new(rate, vec![vec![0.0; size]; channels]);
                self.new_audio_object(AudioClass::Buffer, AudioObject::Buffer(buffer))
            })
        };
        let (input, output) = (make(inputs), make(outputs));
        let (sender, answers) = channel();
        let tap = ScriptTap {
            context,
            node: 0,
            size,
            outputs,
            asks: self.audio.scripted.get_or_insert_with(channel).0.clone(),
            answers,
            awaited,
            waker: self.audio.waker.clone(),
            input: vec![Vec::new(); inputs],
            playing: Vec::new(),
            at: 0,
            pending: 0,
        };
        let mut unit = Unit::new(Dsp::Script(Box::new(tap)), Vec::new());
        unit.mixing.count = inputs;
        unit.mixing.mode = CountMode::Explicit;
        let prototype = self.intrinsics.audio.prototype(AudioClass::ScriptProcessor);
        let object = self.add_node(
            prototype,
            context,
            AudioClass::ScriptProcessor,
            unit,
            NodeKind::Script(Box::new(ScriptState {
                size,
                input,
                output,
                answers: sender,
            })),
        );
        let id = object_id(&object).expect("audio nodes are event targets");
        if let Dsp::Script(tap) = &mut lock(&self.audio.unit(id)).dsp {
            tap.node = id;
        }
        Ok(object)
    }

    // lets the page answer the buffers its script processors have gathered
    fn pump_script_processors(&mut self) -> Result<usize, ScriptError> {
        // an offline render asks for its next buffer soon after an answer, so wait a little for it
        const WAIT: Duration = Duration::from_millis(1);
        const TURN: Duration = Duration::from_millis(8);
        let started = Instant::now();
        let mut offline = false;
        let mut processed = 0;
        while let Some((_, asks)) = &self.audio.scripted {
            let ask = if offline {
                asks.recv_timeout(WAIT).ok()
            } else {
                asks.try_recv().ok()
            };
            let Some(ask) = ask else {
                break;
            };
            processed += 1;
            let context = ask.context;
            if let Some(offline) = self.audio.offline_mut(context) {
                offline.processing = Some(ask.frame);
            }
            let outcome = self.process_script_block(ask);
            let answered = self.audio.offline_mut(context).and_then(|offline| {
                offline.processing = None;
                offline.answered.clone()
            });
            offline = answered.is_some();
            if let Some(answered) = answered {
                // fails only when the renderer has gone, which waits for nothing
                let _ = answered.send(());
            }
            outcome?;
            if started.elapsed() > TURN {
                break;
            }
        }
        Ok(processed)
    }

    fn process_script_block(&mut self, block: ScriptBlock) -> Result<(), ScriptError> {
        let Some(AudioObject::Context(context)) = self.audio.get(block.context) else {
            return Ok(());
        };
        if context.state == "closed" {
            return Ok(());
        }
        let rate = f64::from(context.rate);
        let (id, _target) = match self.live_target(block.node) {
            Some(target) => (block.node, target),
            None => return Ok(()),
        };
        let Some(AudioObject::Node(NodeState {
            kind: NodeKind::Script(script),
            ..
        })) = self.audio.get(id)
        else {
            return Ok(());
        };
        let (input, output) = (script.input.clone(), script.output.clone());
        let (size, answers) = (script.size, script.answers.clone());
        let output_id = output.as_ref().and_then(object_id);
        if let Some(input) = input.as_ref().and_then(object_id) {
            self.audio.buffer(input).fill(block.input);
        }
        if let Some(output) = output_id {
            let buffer = self.audio.buffer(output);
            let silence = vec![vec![0.0; size]; buffer.channels.len()];
            buffer.fill(silence);
        }
        let event = self.new_event(
            "AudioProcessingEvent",
            "audioprocess".to_string(),
            true,
            false,
            false,
            true,
        );
        let time = (block.frame + size as u64) as f64 / rate;
        event.set_field("playbackTime", Value::Number(time));
        event.set_field("inputBuffer", input.map_or(Value::Null, Value::Object));
        event.set_field("outputBuffer", output.map_or(Value::Null, Value::Object));
        self.dispatch(&event, events::ListenerTarget::Object(id))?;
        if let Some(AudioObject::Buffer(buffer)) =
            output_id.and_then(|output| self.audio.objects.get_mut(&output))
        {
            for channel in 0..buffer.channels.len() {
                buffer.sync(channel);
            }
            // fails only when the graph has dropped the node
            let _ = answers.send(buffer.channels.clone());
        }
        self.drain_microtasks()
    }

    pub(super) fn is_audio_buffer(&self, value: &Value) -> bool {
        let Value::Object(object) = value else {
            return false;
        };
        object_id(object)
            .is_some_and(|id| matches!(self.audio.get(id), Some(AudioObject::Buffer(_))))
    }

    fn new_media_stream_source(
        &mut self,
        context: u32,
        prototype: ObjectHandle,
        stream: ObjectHandle,
        failed: &str,
    ) -> Result<ObjectHandle, ScriptError> {
        let Some(sound) = self.stream_sound(&stream) else {
            return Err(self.audio_error(
                "InvalidStateError",
                &format!("{failed}MediaStream has no audio track"),
            ));
        };
        let rate = self.audio.context(context).rate;
        let voice = std::sync::Mutex::new(super::media::live::Voice::new(&sound.heard, sound.rate));
        let sounding = sound.sounding;
        let render = AudioRender::default();
        render.set_sample_rate(rate);
        render.set_feed(Arc::new(move |out: &mut [f32], channels: usize| {
            let gain = f32::from(u8::from(
                sounding.load(std::sync::atomic::Ordering::Acquire),
            ));
            lock(&voice).add_to(out, channels, rate, gain);
        }));
        render.set_running(true);
        let object = self.add_node(
            prototype,
            context,
            AudioClass::MediaStreamSource,
            Unit::new(Dsp::Media(Some(render)), Vec::new()),
            NodeKind::StreamSource {
                stream,
                track: sound.track,
            },
        );
        // a node with sound still to come outlives the page's last reference to it
        let id = object_id(&object).expect("audio nodes are event targets");
        self.held_targets.insert(id, object.clone());
        self.release_stream_sources();
        Ok(object)
    }

    // lets go of the nodes whose track has ended or whose context has closed
    pub(super) fn release_stream_sources(&mut self) {
        let done: Vec<u32> = self
            .audio
            .objects
            .iter()
            .filter_map(|(id, object)| {
                let AudioObject::Node(node) = object else {
                    return None;
                };
                let NodeKind::StreamSource { track, .. } = &node.kind else {
                    return None;
                };
                let ended = object_id(track).is_none_or(|track| !self.track_is_live(track));
                let open = matches!(
                    self.audio.get(node.context),
                    Some(AudioObject::Context(context)) if context.state != "closed"
                );
                (ended || !open).then_some(*id)
            })
            .collect();
        for id in done {
            self.held_targets.remove(&id);
        }
    }

    fn new_media_stream_destination_node(
        &mut self,
        context: u32,
        prototype: ObjectHandle,
    ) -> ObjectHandle {
        let rate = self.audio.context(context).rate;
        let heard = Heard::default();
        let label = "AudioContext Destination".to_string();
        let track = self.new_audio_track(heard.clone(), rate, label, None);
        let stream = self.new_media_stream_with_tracks(vec![track]);
        let mut unit = Unit::new(Dsp::Capture(heard), Vec::new());
        unit.mixing.mode = CountMode::Explicit;
        self.add_node(
            prototype,
            context,
            AudioClass::MediaStreamDestination,
            unit,
            NodeKind::StreamDestination(stream),
        )
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_audio_convolver_shaper(
        &mut self,
        id: u32,
        member: AudioMember,
        value: Value,
    ) -> Result<Value, ScriptError> {
        let unit = self.audio.unit(id);
        let context = self.audio.node(id).context;
        match member {
            AudioMember::SetConvolverBuffer => {
                let buffer = match (&value, audio_id(&value)) {
                    (Value::Null, _) => None,
                    (Value::Object(object), Some(id))
                        if matches!(self.audio.get(id), Some(AudioObject::Buffer(_))) =>
                    {
                        Some((object.clone(), id))
                    }
                    _ => {
                        return Err(self.type_error(
                            "Failed to set the 'buffer' property on 'ConvolverNode': value is not of type 'AudioBuffer'.",
                        ));
                    }
                };
                let impulse = match &buffer {
                    None => None,
                    Some((_, id)) => Some(self.impulse_response(*id, context)?),
                };
                let NodeKind::Convolver {
                    buffer: held,
                    normalize,
                } = &mut self.audio.node(id).kind
                else {
                    unreachable!("checked against the member's interface");
                };
                *held = buffer.map(|(object, _)| object);
                let normalize = *normalize;
                if let Dsp::Convolver {
                    node,
                    frames,
                    stereo,
                } = &mut lock(&unit).dsp
                {
                    node.clear_impulse_response();
                    node.set_normalize(normalize);
                    (*frames, *stereo) = (0, false);
                    if let Some((channels, rate)) = impulse {
                        (*frames, *stereo) = (channels[0].len(), channels.len() > 1);
                        node.set_impulse_response(channels, rate)
                            .expect("the channels were checked above");
                    }
                }
                Ok(Value::Undefined)
            }
            AudioMember::ConvolverBuffer | AudioMember::ConvolverNormalize => {
                let NodeKind::Convolver { buffer, normalize } = &self.audio.node(id).kind else {
                    unreachable!("checked against the member's interface");
                };
                Ok(if member == AudioMember::ConvolverNormalize {
                    Value::Bool(*normalize)
                } else {
                    buffer.clone().map_or(Value::Null, Value::Object)
                })
            }
            AudioMember::SetConvolverNormalize => {
                // heard from the next buffer on
                if let NodeKind::Convolver { normalize, .. } = &mut self.audio.node(id).kind {
                    *normalize = value.truthy();
                }
                Ok(Value::Undefined)
            }
            AudioMember::SetWaveShaperCurve => {
                let view = match value {
                    Value::Null => None,
                    Value::TypedArray(array) if array.borrow().kind == ElementKind::Float32 => {
                        Some(array)
                    }
                    value if !is_primitive(&value) => {
                        let samples = self.read_sequence(value)?;
                        let bytes: Vec<u8> = samples
                            .into_iter()
                            .flat_map(|sample| (sample as f32).to_le_bytes())
                            .collect();
                        let length = bytes.len();
                        let bytes = Rc::new(RefCell::new(bytes.into()));
                        match typed::new_typed(ElementKind::Float32, bytes, 0, length) {
                            Value::TypedArray(array) => Some(array),
                            _ => unreachable!("new_typed creates typed arrays"),
                        }
                    }
                    _ => {
                        return Err(self.type_error(
                            "Failed to set the 'curve' property on 'WaveShaperNode': value is not of type 'Float32Array'.",
                        ));
                    }
                };
                let curve = view.as_ref().map(view_floats);
                if curve.as_ref().is_some_and(|curve| curve.len() < 2) {
                    return Err(self.audio_error(
                        "InvalidStateError",
                        "Failed to set the 'curve' property on 'WaveShaperNode': The curve length provided is less than 2.",
                    ));
                }
                if let Dsp::Shaper { node, curved } = &mut lock(&unit).dsp {
                    *curved = curve.is_some();
                    node.set_curve(curve).expect("the length was checked above");
                }
                if let NodeKind::WaveShaper { curve_view, .. } = &mut self.audio.node(id).kind {
                    *curve_view = view;
                }
                Ok(Value::Undefined)
            }
            AudioMember::WaveShaperCurve | AudioMember::WaveShaperOversample => {
                let NodeKind::WaveShaper {
                    curve_view,
                    oversample,
                } = &self.audio.node(id).kind
                else {
                    unreachable!("checked against the member's interface");
                };
                Ok(if member == AudioMember::WaveShaperCurve {
                    curve_view.clone().map_or(Value::Null, Value::TypedArray)
                } else {
                    Value::String(waveshaper_oversample_name(*oversample).into())
                })
            }
            AudioMember::SetWaveShaperOversample => {
                let name = self.coerce_string(value)?;
                if let Some(kind) = parse_waveshaper_oversample(&name) {
                    if let Dsp::Shaper { node, .. } = &mut lock(&unit).dsp {
                        node.set_oversample(kind);
                    }
                    if let NodeKind::WaveShaper { oversample, .. } = &mut self.audio.node(id).kind {
                        *oversample = kind;
                    }
                }
                Ok(Value::Undefined)
            }
            AudioMember::MediaStreamDestStream
            | AudioMember::MediaElement
            | AudioMember::MediaStream => Ok(match &self.audio.node(id).kind {
                NodeKind::StreamDestination(stream) | NodeKind::StreamSource { stream, .. } => {
                    Value::Object(stream.clone())
                }
                NodeKind::MediaElement(element) => Value::Element(element.clone()),
                _ => unreachable!("checked against the member's interface"),
            }),
            _ => unreachable!(),
        }
    }

    fn impulse_response(
        &mut self,
        buffer: u32,
        context: u32,
    ) -> Result<(Vec<Vec<f32>>, u32), ScriptError> {
        let context_rate = self.audio.context(context).rate;
        let state = self.audio.buffer(buffer);
        for channel in 0..state.channels.len() {
            state.sync(channel);
        }
        let channels: Vec<Vec<f32>> = state.channels.iter().map(|c| c.to_vec()).collect();
        let rate = state.rate.round() as u32;
        let refusal = if !matches!(channels.len(), 1 | 2 | 4) {
            format!(
                "The buffer must have 1, 2, or 4 channels, not {}",
                channels.len()
            )
        } else if rate != context_rate {
            format!(
                "The buffer sample rate of {rate} does not match the context rate of {context_rate} Hz."
            )
        } else if channels[0].is_empty() {
            "The buffer must not be empty.".to_string()
        } else {
            return Ok((channels, rate));
        };
        Err(self.audio_error("NotSupportedError", &refusal))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_audio_dsp(
        &mut self,
        id: u32,
        member: AudioMember,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        let unit = self.audio.unit(id);
        let context = self.audio.node(id).context;
        let rate = self.audio.context(context).rate;
        match member {
            AudioMember::BiquadType => match &lock(&unit).dsp {
                Dsp::Biquad(filter) => Ok(Value::String(
                    biquad_type_name(filter.params().filter_type).into(),
                )),
                _ => unreachable!("checked against the member's interface"),
            },
            AudioMember::SetBiquadType => {
                let name = self.coerce_string(argument(0))?;
                if let (Some(filter_type), Dsp::Biquad(filter)) =
                    (parse_biquad_type(&name), &mut lock(&unit).dsp)
                {
                    let params = BiquadParams {
                        filter_type,
                        ..filter.params()
                    };
                    filter.set_params(params);
                }
                Ok(Value::Undefined)
            }
            AudioMember::BiquadGetFrequencyResponse | AudioMember::IirGetFrequencyResponse => {
                let frequencies = self.float32_argument(argument(0), "getFrequencyResponse")?;
                let magnitudes = self.float32_argument(argument(1), "getFrequencyResponse")?;
                let phases = self.float32_argument(argument(2), "getFrequencyResponse")?;
                let wanted = view_floats(&frequencies);
                if [&magnitudes, &phases]
                    .iter()
                    .any(|view| typed::element_count(&view.borrow()) != wanted.len())
                {
                    return Err(self.audio_error(
                        "InvalidAccessError",
                        "Float32Array arguments to getFrequencyResponse must have matching lengths.",
                    ));
                }
                let unit = lock(&unit);
                let (mags, turns): (Vec<f32>, Vec<f32>) = match &unit.dsp {
                    Dsp::Iir(filter) => wanted
                        .iter()
                        .map(|&frequency| filter.response(f64::from(frequency), rate))
                        .unzip(),
                    Dsp::Biquad(filter) => {
                        let params = BiquadParams {
                            filter_type: filter.params().filter_type,
                            frequency: unit.params[0].value(),
                            detune_cents: unit.params[1].value(),
                            q: unit.params[2].value(),
                            gain_db: unit.params[3].value(),
                        };
                        let nyquist = rate as f32 * 0.5;
                        BiquadFilter::new(params, rate)
                            .frequency_response(&wanted, rate)
                            .into_iter()
                            .zip(&wanted)
                            .map(|(response, frequency)| {
                                if (0.0..=nyquist).contains(frequency) {
                                    response
                                } else {
                                    (f32::NAN, f32::NAN)
                                }
                            })
                            .unzip()
                    }
                    _ => unreachable!("checked against the member's interface"),
                };
                fill_view(&magnitudes, &mags);
                fill_view(&phases, &turns);
                Ok(Value::Undefined)
            }
            AudioMember::CompressorReduction => match &lock(&unit).dsp {
                Dsp::Compressor(node) => Ok(Value::Number(f64::from(node.reduction_db()))),
                _ => unreachable!("checked against the member's interface"),
            },
            AudioMember::OscillatorType => match &lock(&unit).dsp {
                Dsp::Oscillator(oscillator) => Ok(Value::String(oscillator.wave.shape.into())),
                _ => unreachable!("checked against the member's interface"),
            },
            AudioMember::SetOscillatorType => {
                let shape = match self.coerce_string(argument(0))?.as_str() {
                    "sine" => "sine",
                    "square" => "square",
                    "sawtooth" => "sawtooth",
                    "triangle" => "triangle",
                    "custom" => {
                        return Err(self.audio_error(
                            "InvalidStateError",
                            "'type' cannot be set directly to 'custom'.  Use setPeriodicWave() to create a custom Oscillator type.",
                        ));
                    }
                    _ => return Ok(Value::Undefined),
                };
                let mut unit = lock(&unit);
                let wave = Wave::named(shape, rate);
                if let Dsp::Oscillator(oscillator) = &mut unit.dsp {
                    oscillator.wave = wave;
                }
                Ok(Value::Undefined)
            }
            AudioMember::SetPeriodicWave => {
                let wave = match audio_id(&argument(0)).and_then(|id| self.audio.get(id)) {
                    Some(AudioObject::Wave(wave)) => wave.clone(),
                    _ => {
                        return Err(self.type_error(
                            "Failed to execute 'setPeriodicWave' on 'OscillatorNode': parameter 1 is not of type 'PeriodicWave'.",
                        ));
                    }
                };
                if let Dsp::Oscillator(oscillator) = &mut lock(&unit).dsp {
                    oscillator.wave = wave;
                }
                Ok(Value::Undefined)
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_audio_analyser(
        &mut self,
        id: u32,
        member: AudioMember,
        value: Value,
    ) -> Result<Value, ScriptError> {
        let unit = self.audio.unit(id);
        let NodeKind::Analyser(state) = &self.audio.node(id).kind else {
            unreachable!("checked against the member's interface");
        };
        let mut state = *state;
        let settled = match member {
            AudioMember::AnalyserMinDecibels => return Ok(Value::Number(state.min_db)),
            AudioMember::AnalyserMaxDecibels => return Ok(Value::Number(state.max_db)),
            AudioMember::AnalyserSmoothing => return Ok(Value::Number(state.smoothing)),
            AudioMember::SetAnalyserMinDecibels => {
                state.min_db = self.finite(value, "double")?;
                state.min_db < state.max_db
            }
            AudioMember::SetAnalyserMaxDecibels => {
                state.max_db = self.finite(value, "double")?;
                state.min_db < state.max_db
            }
            AudioMember::SetAnalyserSmoothing => {
                state.smoothing = self.finite(value, "double")?;
                (0.0..=1.0).contains(&state.smoothing)
            }
            _ => return self.read_analyser(&unit, member, value),
        };
        if !settled {
            let refusal = if member == AudioMember::SetAnalyserSmoothing {
                format!(
                    "The smoothing value provided ({}) is outside the range [0, 1].",
                    state.smoothing
                )
            } else {
                format!(
                    "The minDecibels ({}) must be less than the maxDecibels ({}).",
                    state.min_db, state.max_db
                )
            };
            return Err(self.audio_error("IndexSizeError", &refusal));
        }
        if let Dsp::Analyser(tap) = &mut lock(&unit).dsp {
            tap.set_decibel_range(state.min_db as f32, state.max_db as f32);
            tap.set_smoothing_time_constant(state.smoothing as f32);
        }
        self.audio.node(id).kind = NodeKind::Analyser(state);
        Ok(Value::Undefined)
    }

    fn read_analyser(
        &mut self,
        unit: &SharedUnit,
        member: AudioMember,
        value: Value,
    ) -> Result<Value, ScriptError> {
        let bytes = matches!(
            member,
            AudioMember::AnalyserGetByteFrequencyData | AudioMember::AnalyserGetByteTimeDomainData
        );
        let size = match member {
            AudioMember::SetAnalyserFftSize => {
                let size = to_u32(self.coerce_number(value.clone())?) as usize;
                if !(32..=32_768).contains(&size) || !size.is_power_of_two() {
                    return Err(self.audio_error(
                        "IndexSizeError",
                        &format!(
                            "The value provided ({size}) is not a power of two in [32, 32768]."
                        ),
                    ));
                }
                size
            }
            _ => 0,
        };
        let mut unit = lock(unit);
        let Dsp::Analyser(tap) = &mut unit.dsp else {
            unreachable!("checked against the member's interface");
        };
        match member {
            AudioMember::AnalyserFftSize => return Ok(Value::Number(tap.fft_size() as f64)),
            AudioMember::AnalyserFrequencyBinCount => {
                return Ok(Value::Number(tap.frequency_bin_count() as f64));
            }
            AudioMember::SetAnalyserFftSize => {
                tap.set_fft_size(size);
                return Ok(Value::Undefined);
            }
            _ => {}
        }
        let view = match value {
            Value::TypedArray(view)
                if match view.borrow().kind {
                    ElementKind::Float32 => !bytes,
                    ElementKind::Uint8 | ElementKind::Uint8Clamped => bytes,
                    _ => false,
                } =>
            {
                view
            }
            _ => {
                let wanted = if bytes { "Uint8Array" } else { "Float32Array" };
                return Err(self.type_error(format!(
                    "Failed to execute method on 'AnalyserNode': parameter 1 is not of type '{wanted}'."
                )));
            }
        };
        if bytes {
            let view = view.borrow();
            let range = typed::byte_range(&view);
            if let Some(window) = view.buffer.borrow_mut().bytes.get_mut(range) {
                if member == AudioMember::AnalyserGetByteFrequencyData {
                    tap.get_byte_frequency_data(window);
                } else {
                    tap.get_byte_time_domain_data(window);
                }
            }
            return Ok(Value::Undefined);
        }
        let mut samples = view_floats(&view);
        if member == AudioMember::AnalyserGetFloatFrequencyData {
            tap.get_float_frequency_data(&mut samples);
        } else {
            tap.get_float_time_domain_data(&mut samples);
        }
        fill_view(&view, &samples);
        Ok(Value::Undefined)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_audio_channels(
        &mut self,
        id: u32,
        member: AudioMember,
        value: Value,
    ) -> Result<Value, ScriptError> {
        let node = self.audio.node(id);
        let (class, unit, context) = (node.class, node.unit.clone(), node.context);
        let limit = match &self.audio.context(context).offline {
            Some(offline) => offline.channels,
            None => 2,
        };
        let mixing = lock(&unit).mixing;
        let name = class_name(class);
        let narrow = matches!(
            class,
            AudioClass::Panner
                | AudioClass::StereoPanner
                | AudioClass::Convolver
                | AudioClass::DynamicsCompressor
        );
        let scripted = class == AudioClass::ScriptProcessor;
        let (wanted, refusal) = match member {
            AudioMember::MaxChannelCount => return Ok(Value::Number(limit as f64)),
            AudioMember::ChannelCount => return Ok(Value::Number(mixing.count as f64)),
            AudioMember::ChannelCountMode => {
                return Ok(Value::String(
                    match mixing.mode {
                        CountMode::Max => "max",
                        CountMode::ClampedMax => "clamped-max",
                        CountMode::Explicit => "explicit",
                    }
                    .into(),
                ));
            }
            AudioMember::ChannelInterpretation => {
                let name = if mixing.speakers {
                    "speakers"
                } else {
                    "discrete"
                };
                return Ok(Value::String(name.into()));
            }
            AudioMember::SetChannelCount => {
                let count = to_u32(self.coerce_number(value)?) as usize;
                let fixed = matches!(
                    class,
                    AudioClass::ChannelMerger | AudioClass::ChannelSplitter
                ) && count != mixing.count;
                let offline = class == AudioClass::Destination
                    && self.audio.context(context).offline.is_some();
                let refusal = if scripted {
                    (count != mixing.count).then(|| {
                        (
                            "NotSupportedError",
                            format!(
                                "Failed to set the 'channelCount' property on 'AudioNode': channelCount cannot be changed from {} to {count}",
                                mixing.count
                            ),
                        )
                    })
                } else if fixed || (offline && count != limit) {
                    Some((
                        "InvalidStateError",
                        format!(
                            "{name}: channelCount cannot be changed from {}",
                            mixing.count
                        ),
                    ))
                } else if class == AudioClass::Destination && !(1..=limit).contains(&count) {
                    Some((
                        "IndexSizeError",
                        format!(
                            "The channel count provided ({count}) is outside the range [1, {limit}]."
                        ),
                    ))
                } else if count == 0 || count > if narrow { 2 } else { MAX_CHANNELS as usize } {
                    let most = if narrow { 2 } else { MAX_CHANNELS };
                    Some((
                        "NotSupportedError",
                        format!(
                            "The channel count provided ({count}) is outside the range [1, {most}]."
                        ),
                    ))
                } else {
                    None
                };
                (Mixing { count, ..mixing }, refusal)
            }
            AudioMember::SetChannelCountMode => {
                let mode = match self.coerce_string(value)?.as_str() {
                    "max" => CountMode::Max,
                    "clamped-max" => CountMode::ClampedMax,
                    "explicit" => CountMode::Explicit,
                    _ => return Ok(Value::Undefined),
                };
                let fixed = matches!(
                    class,
                    AudioClass::ChannelMerger | AudioClass::ChannelSplitter
                ) || (class == AudioClass::Destination
                    && self.audio.context(context).offline.is_some());
                let refusal = if scripted {
                    let wanted = if mode == CountMode::Max {
                        "max"
                    } else {
                        "clamped-max"
                    };
                    (mode != CountMode::Explicit).then(|| {
                        (
                            "NotSupportedError",
                            format!(
                                "Failed to set the 'channelCountMode' property on 'AudioNode': channelCountMode cannot be changed from 'explicit' to '{wanted}'"
                            ),
                        )
                    })
                } else if fixed && mode != CountMode::Explicit {
                    Some((
                        "InvalidStateError",
                        format!("{name}: channelCountMode cannot be changed from 'explicit'"),
                    ))
                } else if narrow && mode == CountMode::Max {
                    Some(("NotSupportedError", format!("{name}: 'max' is not allowed")))
                } else {
                    None
                };
                (Mixing { mode, ..mixing }, refusal)
            }
            AudioMember::SetChannelInterpretation => {
                let speakers = match self.coerce_string(value)?.as_str() {
                    "speakers" => true,
                    "discrete" => false,
                    _ => return Ok(Value::Undefined),
                };
                let fixed = class == AudioClass::ChannelSplitter && speakers;
                let refusal = fixed.then(|| {
                    (
                        "InvalidStateError",
                        format!("{name}: channelInterpretation cannot be changed from 'discrete'"),
                    )
                });
                (Mixing { speakers, ..mixing }, refusal)
            }
            _ => unreachable!(),
        };
        if let Some((kind, message)) = refusal {
            return Err(self.audio_error(kind, &message));
        }
        lock(&unit).mixing = wanted;
        Ok(Value::Undefined)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn resolve_worklet_module_source(&mut self, reference: &str) -> Result<String, String> {
        let trimmed = reference.trim();
        let held = crate::image::decode_data_url(trimmed).or_else(|| self.object_url(trimmed));
        if let Some((_, bytes)) = held {
            let check = self.content_security_policy().url(
                Directive::ScriptElem,
                trimmed,
                Initiator::default(),
            );
            if !self.permits(check) {
                return Err("worklet module was refused by the content security policy".to_string());
            }
            return Ok(crate::encoding::utf8_text(bytes));
        }
        let base_url = self
            .base_url
            .clone()
            .unwrap_or_else(|| self.location.borrow().clone());
        let url = base_url.resolve(trimmed).map_err(|e| e.to_string())?;
        let policies = self.content_security_policy();
        let check = policies.url(
            Directive::ScriptElem,
            &url.to_string(),
            Initiator::default(),
        );
        if !self.permits(check) {
            return Err(format!(
                "worklet module {url} was refused by the content security policy"
            ));
        }
        let resources = self.resources.clone().unwrap_or_default();
        let provider = self.resource_provider.clone();
        let (_, resource) = super::load_as_page(
            &resources,
            provider.as_deref(),
            &ResourceRequest::get(url.clone())
                .with_destination(ResourceDestination::Script)
                .meant_for("audioworklet")
                .guarded(policies.guard(Directive::ScriptElem, Initiator::default())),
            &mut Route::new(self.cors_page().as_deref()),
            "cors",
            "same-origin",
        )
        .map_err(|e| e.message)?
        .ok_or_else(|| format!("worklet module {} was not found", url.path()))?;
        if resource.body().len() > super::workers::MAX_WORKER_SOURCE_BYTES {
            return Err(format!(
                "worklet module exceeds {}",
                super::workers::WORKER_SOURCE_LIMIT
            ));
        }
        Ok(crate::encoding::utf8_text(resource.into_parts().1))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_audio_worklet(
        &mut self,
        id: u32,
        member: AudioMember,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        match member {
            AudioMember::WorkletAddModule => {
                let url_val = argument(0);
                if matches!(url_val, Value::Undefined) {
                    return Ok(Value::Promise(self.rejected_promise_value(self.make_error(
                        "TypeError",
                        "Failed to execute 'addModule' on 'Worklet': 1 argument required, but only 0 present.",
                    ))));
                }
                let reference = self.coerce_string(url_val)?;
                let context_id = match self.audio.get(id) {
                    Some(AudioObject::Worklet(ctx_id)) => *ctx_id,
                    _ => unreachable!("checked against interface"),
                };
                if self.audio.context(context_id).state == "closed" {
                    return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                        "InvalidStateError",
                        "Cannot call addModule on a closed AudioContext.",
                    ))));
                }
                let source = match self.resolve_worklet_module_source(&reference) {
                    Ok(src) => src,
                    Err(msg) => {
                        return Ok(Value::Promise(
                            self.rejected_promise_value(dom_exception("AbortError", &msg)),
                        ));
                    }
                };
                let rate = self.audio.context(context_id).rate;
                let policy = self.worker_policy();
                let tx = {
                    let ctx = self.audio.context(context_id);
                    if ctx.worklet_host.is_none() {
                        match WorkletHost::spawn(rate, policy) {
                            Ok(host) => ctx.worklet_host = Some(host),
                            Err(msg) => {
                                return Ok(Value::Promise(
                                    self.rejected_promise_value(dom_exception("AbortError", &msg)),
                                ));
                            }
                        }
                    }
                    ctx.worklet_host.as_ref().unwrap().tx.clone()
                };
                let (reply_tx, reply_rx) = channel();
                if tx
                    .send(WorkletCommand::AddModule {
                        source,
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                        "AbortError",
                        "AudioWorklet thread stopped",
                    ))));
                }
                match reply_rx.recv() {
                    Ok(Ok(registered)) => {
                        if let Some(host) = self.audio.context(context_id).worklet_host.as_mut() {
                            for (name, descs) in registered {
                                host.registered.insert(name, descs);
                            }
                        }
                        Ok(Value::Promise(self.fulfilled_promise(Value::Undefined)))
                    }
                    Ok(Err(msg)) => Ok(Value::Promise(
                        self.rejected_promise_value(dom_exception("AbortError", &msg)),
                    )),
                    Err(_) => Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                        "AbortError",
                        "AudioWorklet module failed",
                    )))),
                }
            }
            AudioMember::WorkletParameters => {
                let NodeKind::Worklet(w) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::Object(w.params_map.clone()))
            }
            AudioMember::WorkletPort => {
                let NodeKind::Worklet(w) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::Object(w.port.clone()))
            }
            AudioMember::WorkletPortPostMessage => {
                let (context_id, processor_id, closed) = match self.audio.get(id) {
                    Some(AudioObject::WorkletPort(p)) => (p.context, p.processor_id, p.closed),
                    _ => unreachable!("checked against interface"),
                };
                if closed {
                    return Ok(Value::Undefined);
                }
                let payload = argument(0);
                let cloned = self.clone_payload(&payload)?;
                if let Some(AudioObject::Context(ctx)) = self.audio.get(context_id)
                    && let Some(host) = &ctx.worklet_host
                {
                    let _ = host.tx.send(WorkletCommand::PostToProcessor {
                        id: processor_id,
                        message: cloned,
                    });
                }
                Ok(Value::Undefined)
            }
            AudioMember::WorkletPortStart => Ok(Value::Undefined),
            AudioMember::WorkletPortClose => {
                if let Some(AudioObject::WorkletPort(p)) = self.audio.objects.get_mut(&id) {
                    p.closed = true;
                }
                Ok(Value::Undefined)
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_audio_param(
        &mut self,
        id: u32,
        member: AudioMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        let state = self.audio.param(id);
        let (param, context, owner) = (state.param.clone(), state.context, state.owner);
        let now = self.audio.now(context);
        let scheduled = match member {
            AudioMember::ParamValue => return Ok(Value::Number(f64::from(param.value()))),
            AudioMember::DefaultValue => {
                return Ok(Value::Number(f64::from(param.default_value())));
            }
            AudioMember::MinValue => return Ok(Value::Number(f64::from(param.range().0))),
            AudioMember::MaxValue => return Ok(Value::Number(f64::from(param.range().1))),
            AudioMember::ParamAutomationRate => {
                let name = if param.is_k_rate() {
                    "k-rate"
                } else {
                    "a-rate"
                };
                return Ok(Value::String(name.into()));
            }
            AudioMember::SetParamAutomationRate => {
                let slow = match self.coerce_string(argument(0))?.as_str() {
                    "k-rate" => true,
                    "a-rate" => false,
                    _ => return Ok(Value::Undefined),
                };
                let class = owner.map(|(node, _)| self.audio.node(node).class);
                if let Some(class @ (AudioClass::DynamicsCompressor | AudioClass::BufferSource)) =
                    class
                    && slow != param.is_k_rate()
                {
                    return Err(self.audio_error(
                        "InvalidStateError",
                        &format!(
                            "{}: automationRate is fixed and cannot be changed to \"a-rate\"",
                            class_name(class)
                        ),
                    ));
                }
                param.set_k_rate(slow);
                return Ok(Value::Undefined);
            }
            AudioMember::SetParamValue => {
                let value = self.finite(argument(0), "float")? as f32;
                param.set(value, now)
            }
            AudioMember::ParamSetValueAtTime
            | AudioMember::ParamLinearRampToValueAtTime
            | AudioMember::ParamExponentialRampToValueAtTime => {
                let value = self.finite(argument(0), "float")? as f32;
                let time = self.finite(argument(1), "double")?;
                if time < 0.0 {
                    return Err(self.range_error("AudioParam event time must be non-negative."));
                }
                let kind = match member {
                    AudioMember::ParamSetValueAtTime => Automation::Set(value),
                    AudioMember::ParamLinearRampToValueAtTime => Automation::Linear(value),
                    _ if value == 0.0 => {
                        return Err(self.range_error(
                            "The float target value provided (0) should not be in the range (-1.4013e-45, 1.4013e-45).",
                        ));
                    }
                    _ => Automation::Exponential(value),
                };
                param.schedule(time, kind, now)
            }
            AudioMember::ParamSetTargetAtTime => {
                let goal = self.finite(argument(0), "float")? as f32;
                let time = self.finite(argument(1), "double")?;
                let constant = self.finite(argument(2), "float")?;
                if time < 0.0 || constant < 0.0 {
                    return Err(
                        self.range_error("AudioParam setTargetAtTime times must be non-negative.")
                    );
                }
                param.schedule(time, Automation::Target { goal, constant }, now)
            }
            AudioMember::ParamSetValueCurveAtTime => {
                let values: Vec<f32> = self
                    .read_sequence(argument(0))?
                    .into_iter()
                    .map(|value| value as f32)
                    .collect();
                let time = self.finite(argument(1), "double")?;
                let duration = self.finite(argument(2), "double")?;
                if values.len() < 2 {
                    return Err(self.audio_error(
                        "InvalidStateError",
                        &format!(
                            "The curve length provided ({}) is less than the minimum bound (2).",
                            values.len()
                        ),
                    ));
                }
                if time < 0.0 {
                    return Err(self.range_error("AudioParam event time must be non-negative."));
                }
                if duration <= 0.0 {
                    return Err(self.range_error(format!(
                        "Duration ({duration}) must be strictly greater than 0."
                    )));
                }
                let values = values.into();
                param.schedule(time, Automation::Curve { values, duration }, now)
            }
            AudioMember::ParamCancelScheduledValues | AudioMember::ParamCancelAndHoldAtTime => {
                let time = self.finite(argument(0), "double")?;
                let holds = member == AudioMember::ParamCancelAndHoldAtTime;
                if time < 0.0 {
                    let name = if holds {
                        "cancelAndHoldAtTime"
                    } else {
                        "cancelScheduledValues"
                    };
                    return Err(self.range_error(format!("{name} time must be non-negative.")));
                }
                if holds {
                    param.hold(time, now);
                } else {
                    param.cancel(time, now);
                }
                true
            }
            _ => unreachable!(),
        };
        if !scheduled {
            return Err(self.audio_error(
                "NotSupportedError",
                "the automation event overlaps a value curve on this AudioParam",
            ));
        }
        Ok(if member == AudioMember::SetParamValue {
            Value::Undefined
        } else {
            this
        })
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_audio_param_map(
        &mut self,
        id: u32,
        member: AudioMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let entries = match self.audio.get(id) {
            Some(AudioObject::ParamMap(map)) => map.entries.clone(),
            _ => unreachable!("checked against interface"),
        };
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        match member {
            AudioMember::ParamMapSize => Ok(Value::Number(entries.len() as f64)),
            AudioMember::ParamMapGet => {
                let key = self.coerce_string(argument(0))?;
                Ok(entries
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map_or(Value::Undefined, |(_, p)| Value::Object(p.clone())))
            }
            AudioMember::ParamMapHas => {
                let key = self.coerce_string(argument(0))?;
                Ok(Value::Bool(entries.iter().any(|(k, _)| *k == key)))
            }
            AudioMember::ParamMapKeys => Ok(Self::new_array(
                entries
                    .into_iter()
                    .map(|(k, _)| Value::String(k.into()))
                    .collect(),
            )),
            AudioMember::ParamMapValues => Ok(Self::new_array(
                entries.into_iter().map(|(_, p)| Value::Object(p)).collect(),
            )),
            AudioMember::ParamMapEntries => Ok(Self::new_array(
                entries
                    .into_iter()
                    .map(|(k, p)| Self::new_array(vec![Value::String(k.into()), Value::Object(p)]))
                    .collect(),
            )),
            AudioMember::ParamMapForEach => {
                let callback = argument(0);
                let this_arg = argument(1);
                if !is_callable(&callback) {
                    return Err(
                        self.type_error("AudioParamMap.forEach requires a callback function")
                    );
                }
                for (k, p) in entries {
                    self.call_function(
                        callback.clone(),
                        this_arg.clone(),
                        vec![Value::Object(p), Value::String(k.into()), this.clone()],
                    )?;
                }
                Ok(Value::Undefined)
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_audio_spatial_panner(
        &mut self,
        id: u32,
        member: AudioMember,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let argument = arguments.first().cloned().unwrap_or(Value::Undefined);
        let unit = self.audio.unit(id);
        let mut space = match &lock(&unit).dsp {
            Dsp::Spatial { space, .. } => *space,
            _ => unreachable!("checked against the member's interface"),
        };
        match member {
            AudioMember::SpatialPanningModel => {
                let name = if space.hrtf { "HRTF" } else { "equalpower" };
                return Ok(Value::String(name.into()));
            }
            AudioMember::SpatialDistanceModel => {
                return Ok(Value::String(space.distance_model.into()));
            }
            AudioMember::SpatialRefDistance => return Ok(Value::Number(space.ref_distance)),
            AudioMember::SpatialMaxDistance => return Ok(Value::Number(space.max_distance)),
            AudioMember::SpatialRolloffFactor => return Ok(Value::Number(space.rolloff_factor)),
            AudioMember::SpatialConeInnerAngle => return Ok(Value::Number(space.cone_inner_angle)),
            AudioMember::SpatialConeOuterAngle => return Ok(Value::Number(space.cone_outer_angle)),
            AudioMember::SpatialConeOuterGain => return Ok(Value::Number(space.cone_outer_gain)),
            AudioMember::SpatialSetPosition | AudioMember::SpatialSetOrientation => {
                let first = if member == AudioMember::SpatialSetPosition {
                    0
                } else {
                    3
                };
                let params = self.audio.node(id).params[first..first + 3].to_vec();
                return self.set_axes(&params, arguments);
            }
            AudioMember::SetSpatialPanningModel => match self.coerce_string(argument)?.as_str() {
                "equalpower" => space.hrtf = false,
                "HRTF" => space.hrtf = true,
                _ => {}
            },
            AudioMember::SetSpatialDistanceModel => {
                space.distance_model = match self.coerce_string(argument)?.as_str() {
                    "linear" => "linear",
                    "inverse" => "inverse",
                    "exponential" => "exponential",
                    _ => space.distance_model,
                }
            }
            _ => {
                let value = self.finite(argument, "double")?;
                match member {
                    AudioMember::SetSpatialConeInnerAngle => space.cone_inner_angle = value,
                    AudioMember::SetSpatialConeOuterAngle => space.cone_outer_angle = value,
                    AudioMember::SetSpatialConeOuterGain => {
                        if !(0.0..=1.0).contains(&value) {
                            return Err(self.audio_error(
                                "InvalidStateError",
                                "coneOuterGain must be in [0, 1].",
                            ));
                        }
                        space.cone_outer_gain = value;
                    }
                    AudioMember::SetSpatialMaxDistance => {
                        if value <= 0.0 {
                            return Err(self.range_error("maxDistance must be positive."));
                        }
                        space.max_distance = value;
                    }
                    AudioMember::SetSpatialRefDistance => {
                        if value < 0.0 {
                            return Err(self.range_error("refDistance must be non-negative."));
                        }
                        space.ref_distance = value;
                    }
                    AudioMember::SetSpatialRolloffFactor => {
                        if value < 0.0 {
                            return Err(self.range_error("rolloffFactor must be non-negative."));
                        }
                        space.rolloff_factor = value;
                    }
                    _ => unreachable!(),
                }
            }
        }
        if let Dsp::Spatial { space: held, .. } = &mut lock(&unit).dsp {
            *held = space;
        }
        Ok(Value::Undefined)
    }

    fn set_axes(
        &mut self,
        params: &[ObjectHandle],
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let mut values = Vec::with_capacity(params.len());
        for index in 0..params.len() {
            let value = arguments.get(index).cloned().unwrap_or(Value::Undefined);
            values.push(value);
        }
        for value in &mut values {
            *value = Value::Number(self.finite(value.clone(), "float")?);
        }
        for (param, value) in params.iter().zip(values) {
            self.call_audio(
                AudioMember::SetParamValue,
                Value::Object(param.clone()),
                vec![value],
            )?;
        }
        Ok(Value::Undefined)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_audio_source(
        &mut self,
        id: u32,
        member: AudioMember,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        let node = self.audio.node(id);
        let (unit, plays_buffer) = (node.unit.clone(), node.class == AudioClass::BufferSource);
        let interface = if plays_buffer {
            "AudioBufferSourceNode"
        } else {
            "AudioScheduledSourceNode"
        };
        match member {
            AudioMember::Start => {
                let when = self.optional_finite(argument(0), 0.0)?;
                let (offset, duration) = match argument(2) {
                    _ if !plays_buffer => (0.0, None),
                    Value::Undefined => (self.optional_finite(argument(1), 0.0)?, None),
                    duration => (
                        self.optional_finite(argument(1), 0.0)?,
                        Some(self.finite(duration, "double")?),
                    ),
                };
                if self.audio.source(id).start.is_some() {
                    return Err(self.audio_error(
                        "InvalidStateError",
                        &format!("Failed to execute 'start' on '{interface}': cannot call start more than once."),
                    ));
                }
                for (name, value) in [("start time", when), ("offset", offset)]
                    .into_iter()
                    .chain(duration.map(|duration| ("duration", duration)))
                {
                    if value < 0.0 {
                        return Err(self.range_error(format!(
                            "The {name} provided ({value}) is less than the minimum bound (0)."
                        )));
                    }
                }
                self.audio.source(id).start = Some((when, offset, duration));
                self.launch(id);
            }
            AudioMember::Stop => {
                let when = self.optional_finite(argument(0), 0.0)?;
                if self.audio.source(id).start.is_none() {
                    return Err(self.audio_error(
                        "InvalidStateError",
                        &format!("Failed to execute 'stop' on '{interface}': cannot call stop without calling start first."),
                    ));
                }
                if when < 0.0 {
                    return Err(self.range_error(format!(
                        "The stop time provided ({when}) is less than the minimum bound (0)."
                    )));
                }
                if let Some(schedule) = lock(&unit).schedule() {
                    schedule.stop = Some(when);
                }
            }
            AudioMember::Buffer => {
                let buffer = self.audio.source(id).buffer.clone();
                return Ok(buffer.map_or(Value::Null, Value::Object));
            }
            AudioMember::SetBuffer => {
                let buffer = match argument(0) {
                    Value::Null => None,
                    Value::Object(object)
                        if object_id(&object).is_some_and(|buffer| {
                            matches!(self.audio.get(buffer), Some(AudioObject::Buffer(_)))
                        }) =>
                    {
                        Some(object)
                    }
                    _ => {
                        return Err(self.type_error(
                            "Failed to set the 'buffer' property on 'AudioBufferSourceNode': The provided value is not of type 'AudioBuffer'.",
                        ));
                    }
                };
                let source = self.audio.source(id);
                if buffer.is_some() && source.had_buffer {
                    return Err(self.audio_error(
                        "InvalidStateError",
                        "Failed to set the 'buffer' property on 'AudioBufferSourceNode': Cannot set buffer to non-null after it has been already been set to a non-null buffer",
                    ));
                }
                source.had_buffer |= buffer.is_some();
                if buffer.is_none()
                    && let Dsp::Player(player) = &mut lock(&unit).dsp
                {
                    player.channels.clear();
                }
                source.buffer = buffer;
                self.launch(id);
            }
            AudioMember::Loop
            | AudioMember::LoopStart
            | AudioMember::LoopEnd
            | AudioMember::SetLoop
            | AudioMember::SetLoopStart
            | AudioMember::SetLoopEnd => {
                let seconds = match member {
                    AudioMember::SetLoopStart | AudioMember::SetLoopEnd => {
                        self.finite(argument(0), "double")?
                    }
                    _ => 0.0,
                };
                let mut unit = lock(&unit);
                let Dsp::Player(player) = &mut unit.dsp else {
                    unreachable!("checked against the member's interface");
                };
                match member {
                    AudioMember::Loop => return Ok(Value::Bool(player.looped)),
                    AudioMember::LoopStart => return Ok(Value::Number(player.loop_start)),
                    AudioMember::LoopEnd => return Ok(Value::Number(player.loop_end)),
                    AudioMember::SetLoop => player.looped = argument(0).truthy(),
                    AudioMember::SetLoopStart => player.loop_start = seconds,
                    _ => player.loop_end = seconds,
                }
            }
            _ => unreachable!(),
        }
        Ok(Value::Undefined)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn create_audio_node(
        &mut self,
        context: u32,
        member: AudioMember,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        let class = match member {
            AudioMember::CreateGain => AudioClass::Gain,
            AudioMember::CreateBufferSource => AudioClass::BufferSource,
            AudioMember::CreateBiquadFilter => AudioClass::BiquadFilter,
            AudioMember::CreateDynamicsCompressor => AudioClass::DynamicsCompressor,
            AudioMember::CreateStereoPanner => AudioClass::StereoPanner,
            AudioMember::CreatePanner => AudioClass::Panner,
            AudioMember::CreateAnalyser => AudioClass::Analyser,
            AudioMember::CreateConvolver => AudioClass::Convolver,
            AudioMember::CreateWaveShaper => AudioClass::WaveShaper,
            AudioMember::CreateOscillator => AudioClass::Oscillator,
            AudioMember::CreateConstantSource => AudioClass::ConstantSource,
            AudioMember::CreateDelay => AudioClass::Delay,
            AudioMember::CreateIirFilter => AudioClass::IirFilter,
            AudioMember::CreateChannelSplitter => AudioClass::ChannelSplitter,
            AudioMember::CreateChannelMerger => AudioClass::ChannelMerger,
            AudioMember::CreatePeriodicWave => AudioClass::PeriodicWave,
            AudioMember::CreateMediaStreamDestination => AudioClass::MediaStreamDestination,
            AudioMember::CreateMediaStreamSource => AudioClass::MediaStreamSource,
            _ => AudioClass::MediaElementSource,
        };
        let prototype = self.intrinsics.audio.prototype(class);
        let object = match class {
            AudioClass::Delay => {
                let longest = self.optional_finite(argument(0), 1.0)?;
                self.new_delay_node(context, prototype, longest)?
            }
            AudioClass::IirFilter => {
                self.new_iir_filter(context, prototype, argument(0), argument(1))?
            }
            AudioClass::ChannelSplitter | AudioClass::ChannelMerger => {
                let ports = match argument(0) {
                    Value::Undefined => None,
                    value => Some(to_u32(self.coerce_number(value)?)),
                };
                self.new_channel_node(context, class, prototype, ports)?
            }
            AudioClass::PeriodicWave => {
                let normalize = !self.option(&argument(2), "disableNormalization")?.truthy();
                let (real, imag) = (Some(argument(0)), Some(argument(1)));
                return self.new_wave(context, prototype, real, imag, normalize);
            }
            AudioClass::MediaStreamDestination => {
                self.new_media_stream_destination_node(context, prototype)
            }
            AudioClass::MediaElementSource => {
                self.new_media_element_source(context, prototype, argument(0))?
            }
            AudioClass::MediaStreamSource => {
                const FAILED: &str =
                    "Failed to execute 'createMediaStreamSource' on 'AudioContext': ";
                let Some(stream) = self.media_stream(&argument(0)) else {
                    return Err(self
                        .type_error(format!("{FAILED}parameter 1 is not of type 'MediaStream'.")));
                };
                self.new_media_stream_source(context, prototype, stream, FAILED)?
            }
            _ => self.new_node(context, class, prototype),
        };
        Ok(Value::Object(object))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn call_audio(
        &mut self,
        member: AudioMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let id = audio_id(&this).filter(|id| {
            self.audio
                .get(*id)
                .is_some_and(|object| inherits(object.class(), owner(member)))
        });
        let Some(id) = id else {
            return Err(self.type_error("Illegal invocation"));
        };
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        let number = |value: f64| -> Result<Value, ScriptError> { Ok(Value::Number(value)) };
        match member {
            AudioMember::SampleRate => number(f64::from(self.audio.context(id).rate)),
            AudioMember::CurrentTime => number(self.audio.now(id)),
            AudioMember::State => Ok(Value::String(self.audio.context(id).state.into())),
            AudioMember::Destination => {
                Ok(Value::Object(self.audio.context(id).destination.clone()))
            }
            AudioMember::Listener => Ok(Value::Object(self.audio.context(id).listener.clone())),
            AudioMember::AudioWorklet => Ok(Value::Object(self.audio.context(id).worklet.clone())),
            AudioMember::CreateGain
            | AudioMember::CreateBufferSource
            | AudioMember::CreateBiquadFilter
            | AudioMember::CreateDynamicsCompressor
            | AudioMember::CreateDelay
            | AudioMember::CreateStereoPanner
            | AudioMember::CreatePanner
            | AudioMember::CreateAnalyser
            | AudioMember::CreateConvolver
            | AudioMember::CreateWaveShaper
            | AudioMember::CreateOscillator
            | AudioMember::CreateConstantSource
            | AudioMember::CreateIirFilter
            | AudioMember::CreateChannelSplitter
            | AudioMember::CreateChannelMerger
            | AudioMember::CreatePeriodicWave
            | AudioMember::CreateMediaStreamDestination
            | AudioMember::CreateMediaElementSource
            | AudioMember::CreateMediaStreamSource => {
                self.create_audio_node(id, member, &arguments)
            }
            AudioMember::CreateBuffer => {
                let channels = to_u32(self.coerce_number(argument(0))?);
                let length = to_u32(self.coerce_number(argument(1))?);
                let rate = self.coerce_number(argument(2))?;
                let prototype = self.intrinsics.audio.prototype(AudioClass::Buffer);
                self.new_buffer(prototype, channels, length, rate)
            }
            AudioMember::CreateScriptProcessor => {
                self.new_script_processor(id, &arguments).map(Value::Object)
            }
            AudioMember::ScriptBufferSize => match &self.audio.node(id).kind {
                NodeKind::Script(script) => number(script.size as f64),
                _ => Ok(Value::Undefined),
            },
            AudioMember::RenderQuantumSize => number(web_audio::QUANTUM as f64),
            AudioMember::BaseLatency => number(self.audio.context(id).base_latency),
            AudioMember::OutputLatency => number(self.audio.output_latency(id)),
            AudioMember::OutputTimestamp => {
                let time = (self.audio.now(id) - self.audio.output_latency(id)).max(0.0);
                let clock = if time > 0.0 {
                    self.page_time.now()
                } else {
                    0.0
                };
                Ok(plain_object([
                    ("contextTime".to_string(), Value::Number(time)),
                    ("performanceTime".to_string(), Value::Number(clock)),
                ]))
            }
            AudioMember::SinkId => Ok(match &self.audio.context(id).sink {
                Some(sink) => Value::Object(sink.clone()),
                None => Value::String("".into()),
            }),
            AudioMember::SetSinkId => Ok(Value::Promise(match self.set_sink(id, &arguments) {
                Ok(()) => self.fulfilled_promise(Value::Undefined),
                Err(error) => {
                    let error = self.take_thrown(error);
                    self.rejected_promise_value(error)
                }
            })),
            AudioMember::SinkType => Ok(Value::String("none".into())),
            AudioMember::DecodeAudioData => Ok(self.decode_audio(id, &arguments)),
            AudioMember::Resume | AudioMember::Suspend | AudioMember::Close => {
                Ok(self.change_context(id, member))
            }
            AudioMember::StartRendering => Ok(self.start_rendering(id)),
            AudioMember::SuspendOffline => self.suspend_offline(id, argument(0)),
            AudioMember::ResumeOffline => Ok(self.resume_offline(id)),
            AudioMember::OfflineLength => number(self.audio.offline(id).length as f64),
            AudioMember::Connect => self.connect_audio(id, &arguments),
            AudioMember::Disconnect => {
                self.disconnect_audio(id, &arguments)?;
                Ok(Value::Undefined)
            }
            AudioMember::Context => {
                let context = self.audio.node(id).context;
                Ok(self.live_target(context).map_or(Value::Null, Value::Object))
            }
            AudioMember::NumberOfInputs => {
                let unit = self.audio.unit(id);
                let inputs = lock(&unit).inputs;
                number(inputs as f64)
            }
            AudioMember::NumberOfOutputs => number(self.node_outputs(id) as f64),
            AudioMember::ChannelCount
            | AudioMember::MaxChannelCount
            | AudioMember::SetChannelCount
            | AudioMember::ChannelCountMode
            | AudioMember::SetChannelCountMode
            | AudioMember::ChannelInterpretation
            | AudioMember::SetChannelInterpretation => {
                self.call_audio_channels(id, member, argument(0))
            }
            AudioMember::NodeParam(_, index) => {
                let params = match self.audio.get(id) {
                    Some(AudioObject::Node(node)) => &node.params,
                    Some(AudioObject::Listener(listener)) => &listener.params,
                    _ => unreachable!("checked against the member's interface"),
                };
                Ok(Value::Object(params[usize::from(index)].clone()))
            }
            AudioMember::BiquadType
            | AudioMember::SetBiquadType
            | AudioMember::BiquadGetFrequencyResponse
            | AudioMember::IirGetFrequencyResponse
            | AudioMember::CompressorReduction
            | AudioMember::OscillatorType
            | AudioMember::SetOscillatorType
            | AudioMember::SetPeriodicWave => self.call_audio_dsp(id, member, &arguments),
            AudioMember::AnalyserFftSize
            | AudioMember::SetAnalyserFftSize
            | AudioMember::AnalyserFrequencyBinCount
            | AudioMember::AnalyserMinDecibels
            | AudioMember::SetAnalyserMinDecibels
            | AudioMember::AnalyserMaxDecibels
            | AudioMember::SetAnalyserMaxDecibels
            | AudioMember::AnalyserSmoothing
            | AudioMember::SetAnalyserSmoothing
            | AudioMember::AnalyserGetFloatFrequencyData
            | AudioMember::AnalyserGetByteFrequencyData
            | AudioMember::AnalyserGetFloatTimeDomainData
            | AudioMember::AnalyserGetByteTimeDomainData => {
                self.call_audio_analyser(id, member, argument(0))
            }
            AudioMember::ConvolverBuffer
            | AudioMember::SetConvolverBuffer
            | AudioMember::ConvolverNormalize
            | AudioMember::SetConvolverNormalize
            | AudioMember::WaveShaperCurve
            | AudioMember::SetWaveShaperCurve
            | AudioMember::WaveShaperOversample
            | AudioMember::SetWaveShaperOversample
            | AudioMember::MediaStreamDestStream
            | AudioMember::MediaElement
            | AudioMember::MediaStream => self.call_audio_convolver_shaper(id, member, argument(0)),
            AudioMember::WorkletAddModule
            | AudioMember::WorkletParameters
            | AudioMember::WorkletPort
            | AudioMember::WorkletPortPostMessage
            | AudioMember::WorkletPortStart
            | AudioMember::WorkletPortClose => self.call_audio_worklet(id, member, &arguments),
            AudioMember::ParamValue
            | AudioMember::SetParamValue
            | AudioMember::DefaultValue
            | AudioMember::MinValue
            | AudioMember::MaxValue
            | AudioMember::ParamAutomationRate
            | AudioMember::SetParamAutomationRate
            | AudioMember::ParamSetValueAtTime
            | AudioMember::ParamLinearRampToValueAtTime
            | AudioMember::ParamExponentialRampToValueAtTime
            | AudioMember::ParamSetTargetAtTime
            | AudioMember::ParamSetValueCurveAtTime
            | AudioMember::ParamCancelScheduledValues
            | AudioMember::ParamCancelAndHoldAtTime => {
                self.call_audio_param(id, member, this, &arguments)
            }
            AudioMember::ParamMapSize
            | AudioMember::ParamMapGet
            | AudioMember::ParamMapHas
            | AudioMember::ParamMapKeys
            | AudioMember::ParamMapValues
            | AudioMember::ParamMapEntries
            | AudioMember::ParamMapForEach => {
                self.call_audio_param_map(id, member, this, &arguments)
            }
            AudioMember::ListenerSetPosition => {
                let params = self.audio.listener(id).params[..3].to_vec();
                self.set_axes(&params, &arguments)
            }
            AudioMember::ListenerSetOrientation => {
                let params = self.audio.listener(id).params[3..].to_vec();
                self.set_axes(&params, &arguments)
            }
            AudioMember::SpatialPanningModel
            | AudioMember::SetSpatialPanningModel
            | AudioMember::SpatialDistanceModel
            | AudioMember::SetSpatialDistanceModel
            | AudioMember::SpatialRefDistance
            | AudioMember::SetSpatialRefDistance
            | AudioMember::SpatialMaxDistance
            | AudioMember::SetSpatialMaxDistance
            | AudioMember::SpatialRolloffFactor
            | AudioMember::SetSpatialRolloffFactor
            | AudioMember::SpatialConeInnerAngle
            | AudioMember::SetSpatialConeInnerAngle
            | AudioMember::SpatialConeOuterAngle
            | AudioMember::SetSpatialConeOuterAngle
            | AudioMember::SpatialConeOuterGain
            | AudioMember::SetSpatialConeOuterGain
            | AudioMember::SpatialSetPosition
            | AudioMember::SpatialSetOrientation => {
                self.call_audio_spatial_panner(id, member, &arguments)
            }
            AudioMember::Start
            | AudioMember::Stop
            | AudioMember::Buffer
            | AudioMember::SetBuffer
            | AudioMember::Loop
            | AudioMember::SetLoop
            | AudioMember::LoopStart
            | AudioMember::SetLoopStart
            | AudioMember::LoopEnd
            | AudioMember::SetLoopEnd => self.call_audio_source(id, member, &arguments),
            AudioMember::BufferRate => number(f64::from(self.audio.buffer(id).rate)),
            AudioMember::Length => number(self.audio.buffer(id).length as f64),
            AudioMember::Duration => {
                let buffer = self.audio.buffer(id);
                number(buffer.length as f64 / f64::from(buffer.rate))
            }
            AudioMember::NumberOfChannels => number(self.audio.buffer(id).channels.len() as f64),
            AudioMember::GetChannelData => {
                let channel = self.channel_index(id, argument(0))?;
                Ok(Value::TypedArray(self.audio.buffer(id).view(channel)))
            }
            AudioMember::CopyFromChannel => {
                let target = self.float32_argument(argument(0), "copyFromChannel")?;
                let channel = self.channel_index(id, argument(1))?;
                let start = self.start_index(id, argument(2))?;
                let buffer = self.audio.buffer(id);
                buffer.sync(channel);
                let samples = buffer.channels[channel].clone();
                fill_view(&target, &samples[start..]);
                Ok(Value::Undefined)
            }
            AudioMember::CopyToChannel => {
                let source = self.float32_argument(argument(0), "copyToChannel")?;
                let channel = self.channel_index(id, argument(1))?;
                let start = self.start_index(id, argument(2))?;
                let samples = view_floats(&source);
                let buffer = self.audio.buffer(id);
                buffer.sync(channel);
                let mut data = buffer.channels[channel].to_vec();
                for (slot, sample) in data[start..].iter_mut().zip(&samples) {
                    *slot = *sample;
                }
                if let Some(view) = &buffer.views[channel] {
                    fill_view(view, &data);
                }
                buffer.channels[channel] = data.into();
                Ok(Value::Undefined)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::Document;

    // speakers that play only when the test pulls their frames
    #[derive(Default)]
    struct Pulled(RefCell<Option<AudioRender>>);

    struct Opened(u32);

    impl AudioOutput for Opened {
        fn sample_rate(&self) -> u32 {
            self.0
        }
    }

    impl AudioDevice for Pulled {
        fn open(
            &self,
            sample_rate: Option<u32>,
            render: AudioRender,
        ) -> Result<Box<dyn AudioOutput>, String> {
            *self.0.borrow_mut() = Some(render);
            Ok(Box::new(Opened(sample_rate.unwrap_or(48_000))))
        }
    }

    #[test]
    fn offline_graphs_render_the_expected_samples() {
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(
            Document::parse_markup("<p></p>").unwrap(),
        )));
        runtime
            .execute(
                r#"
            const show = (name, list) => console.log(name + ' ' + Array.from(list, v => +v.toFixed(3)).join(' '));
            const render = async (name, build, spots, channels = 1) => {
                const c = new OfflineAudioContext(channels, 1024, 44100);
                await build(c);
                const b = await c.startRendering();
                for (let i = 0; i < channels; i++) show(name, spots.map(s => b.getChannelData(i)[s]));
            };
            const one = c => { const s = new ConstantSourceNode(c); s.start(); return s; };
            const refused = (name, call) => { try { call(); console.log(name + ' ok'); } catch (e) { console.log(name + ' ' + e.name); } };
            const code = `registerProcessor('mix', class extends AudioWorkletProcessor {
                static get parameterDescriptors() { return [{ name: 'slow', automationRate: 'k-rate', defaultValue: 2 }]; }
                process(inputs, outputs, { slow }) {
                    for (let i = 0; i < 128; i++) {
                        outputs[0][0][i] = inputs[0][0][i] * slow[0];
                        outputs[1][0][i] = inputs[1][0][i] + slow.length;
                    }
                    return true;
                }
            })`;
            (async () => {
                await render('sine', c => {
                    const o = new OscillatorNode(c, { frequency: 11025 }); o.connect(c.destination); o.start();
                }, [0, 1, 2, 3]);
                await render('ramp', c => {
                    const s = one(c), g = new GainNode(c, { gain: 0 }); s.connect(g).connect(c.destination);
                    g.gain.setValueAtTime(0, 0); g.gain.linearRampToValueAtTime(1, 512 / 44100);
                    g.gain.setValueCurveAtTime([1, 0, 1], 600 / 44100, 200 / 44100);
                }, [0, 128, 256, 512, 650, 700, 750, 1000]);
                await render('modulated', c => {
                    const s = one(c), g = new GainNode(c, { gain: 0.25 }); s.connect(g).connect(c.destination); one(c).connect(g.gain);
                }, [0, 500]);
                await render('iir', c => {
                    one(c).connect(new IIRFilterNode(c, { feedforward: [0.5], feedback: [1, -0.5] })).connect(c.destination);
                }, [0, 1, 2, 100]);
                await render('swapped', c => {
                    const m = new ChannelMergerNode(c, { numberOfInputs: 2 }), split = new ChannelSplitterNode(c, { numberOfOutputs: 2 });
                    one(c).connect(new StereoPannerNode(c, { pan: -1 })).connect(split);
                    split.connect(m, 0, 1); split.connect(m, 1, 0); m.connect(c.destination);
                }, [0, 500], 2);
                await render('panner', c => {
                    one(c).connect(new PannerNode(c, { positionX: 2, refDistance: 1, rolloffFactor: 1 })).connect(c.destination);
                }, [500], 2);
                await render('suspended', c => {
                    const g = new GainNode(c); one(c).connect(g).connect(c.destination);
                    c.suspend(300 / 44100).then(() => { console.log('at ' + Math.round(c.currentTime * 44100)); g.gain.value = 0.25; c.resume(); });
                }, [0, 383, 384, 1000]);
                await render('worklet', async c => {
                    await c.audioWorklet.addModule('data:text/javascript,' + encodeURIComponent(code));
                    const w = new AudioWorkletNode(c, 'mix', { numberOfInputs: 2, numberOfOutputs: 2, outputChannelCount: [1, 1] });
                    const s = one(c); s.connect(w, 0, 0); s.connect(w, 0, 1);
                    const m = new ChannelMergerNode(c, { numberOfInputs: 2 }); w.connect(m, 0, 0); w.connect(m, 1, 1); m.connect(c.destination);
                }, [0, 1000], 2);
                const c = new OfflineAudioContext(1, 128, 44100), g = new GainNode(c);
                g.gain.setValueCurveAtTime([0, 1], 1, 1);
                refused('overlap', () => g.gain.setValueAtTime(1, 1.5));
                refused('ramp to zero', () => g.gain.exponentialRampToValueAtTime(0, 3));
                refused('merger count', () => { new ChannelMergerNode(c).channelCount = 2; });
                refused('panner mode', () => { new PannerNode(c).channelCountMode = 'max'; });
                refused('fixed rate', () => { new AudioBufferSourceNode(c).playbackRate.automationRate = 'a-rate'; });
                c.oncomplete = e => console.log(e.constructor.name + ' ' + e.renderedBuffer.length + ' ' + c.state);
                await c.startRendering();
            })().catch(e => console.log('threw ' + e.name + ' ' + e.message));
        "#,
            )
            .unwrap();
        for _ in 0..5000 {
            runtime.pump().unwrap();
            runtime.advance_time(1).unwrap();
            if runtime
                .logs()
                .last()
                .is_some_and(|line| line.contains("CompletionEvent") || line.contains("threw"))
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(
            runtime.logs(),
            [
                "sine 0 1 0 -1",
                "ramp 0 0.25 0.5 1 0.5 0 0.5 1",
                "modulated 1.25 1.25",
                "iir 0.5 0.75 0.875 1",
                "swapped 0 0",
                "swapped 1 1",
                "panner 0",
                "panner 0.5",
                "at 384",
                "suspended 1 1 0.25 0.25",
                "worklet 2 2",
                "worklet 2 2",
                "overlap NotSupportedError",
                "ramp to zero RangeError",
                "merger count InvalidStateError",
                "panner mode NotSupportedError",
                "fixed rate InvalidStateError",
                "OfflineAudioCompletionEvent 128 closed",
            ]
        );
    }

    #[test]
    fn script_processors_play_the_pages_answers_two_buffers_later() {
        let mut runtime =
            ScriptRuntime::new(Rc::new(RefCell::new(Document::parse("<p>x</p>").unwrap())));
        runtime
            .execute(
                r#"
            const refused = (name, f) => { try { f(); console.log(name + ' ok'); } catch (e) { console.log(name + ' ' + e.name); } };
            const render = async (name, inputs, outputs, handler, joined = true) => {
                const c = new OfflineAudioContext(1, 1536, 8000);
                const n = c.createScriptProcessor(256, inputs, outputs);
                let events = 0;
                n.onaudioprocess = e => handler(e, ++events, n, c);
                const s = new ConstantSourceNode(c);
                s.connect(n); s.start();
                if (joined) n.connect(c.destination);
                const d = (await c.startRendering()).getChannelData(0);
                console.log(name, events, [0, 511, 512, 767, 768, 1024, 1535].map(i => d[i]).join(' '));
            };
            (async () => {
                await render('doubled', 1, 1, (e, count) => {
                    e.outputBuffer.getChannelData(0).set(e.inputBuffer.getChannelData(0).map(v => v * 2 * count));
                });
                await render('times', 1, 1, (e, count, n, c) => {
                    if (count < 3) console.log(e.type, e.isTrusted, e.target === n, c.currentTime * 8000, e.playbackTime * 8000);
                });
                await render('no input', 0, 1, (e, count) => {
                    if (count === 1) console.log(e.inputBuffer);
                    e.outputBuffer.getChannelData(0).fill(3);
                });
                await render('unjoined', 1, 1, () => {}, false);
                await render('cut', 1, 1, (e, count, n) => {
                    e.outputBuffer.getChannelData(0).fill(1);
                    if (count === 2) n.disconnect();
                });
                await render('dropped', 1, 1, (e, count, n) => {
                    e.outputBuffer.getChannelData(0).fill(count);
                    if (count === 2) n.onaudioprocess = null;
                });
                const c = new OfflineAudioContext(1, 128, 8000), n = c.createScriptProcessor(0, 1, 0);
                console.log(n.bufferSize, n.channelCount, n.channelCountMode, c.renderQuantumSize);
                refused('size', () => c.createScriptProcessor(300));
                refused('no channels', () => c.createScriptProcessor(256, 0, 0));
                refused('count', () => { n.channelCount = 2; });
                refused('mode', () => { n.channelCountMode = 'max'; });
                refused('no output', () => n.connect(c.destination));
                refused('event', () => new AudioProcessingEvent('q', { inputBuffer: null }));
                console.log('done');
            })().catch(e => console.log('done threw ' + e.name + ' ' + e.message));
        "#,
            )
            .unwrap();
        for _ in 0..5000 {
            runtime.pump().unwrap();
            runtime.advance_time(1).unwrap();
            if runtime
                .logs()
                .last()
                .is_some_and(|line| line.starts_with("done"))
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(
            runtime.logs(),
            [
                "doubled 6 0 0 2 2 4 6 8",
                "audioprocess true true 128 384",
                "audioprocess true true 384 640",
                "times 6 0 0 0 0 0 0 0",
                "null",
                "no input 6 0 0 3 3 3 3 3",
                "unjoined 0 0 0 0 0 0 0 0",
                "cut 2 0 0 0 0 0 0 0",
                "dropped 2 0 0 1 1 2 0 0",
                "256 1 explicit 128",
                "size IndexSizeError",
                "no channels IndexSizeError",
                "count NotSupportedError",
                "mode NotSupportedError",
                "no output InvalidAccessError",
                "event TypeError",
                "done",
            ]
        );
    }

    #[test]
    fn a_context_can_play_nowhere_and_says_which_device_it_uses() {
        let mut runtime =
            ScriptRuntime::new(Rc::new(RefCell::new(Document::parse("<p>x</p>").unwrap())));
        runtime
            .execute(
                r#"
            (async () => {
                const c = new AudioContext({ latencyHint: 'playback' });
                console.log(c.baseLatency, c.outputLatency, JSON.stringify(c.getOutputTimestamp()));
                c.onsinkchange = e => console.log(e.type, String(c.sinkId));
                await c.setSinkId({ type: 'none' });
                await new Promise(done => setTimeout(done, 5));
                console.log(c.sinkId instanceof AudioSinkInfo, c.sinkId.type);
                await c.setSinkId('');
                for (const sink of ['nope', { type: 'x' }]) await c.setSinkId(sink).catch(e => console.log(e.name));
                console.log(new AudioContext({ sinkId: { type: 'none' } }).sinkId.type);
                try { new AudioContext({ latencyHint: 'x' }); } catch (e) { console.log(e.name); }
                await c.close();
                await c.setSinkId('').catch(e => console.log(e.name));
                console.log('done');
            })().catch(e => console.log('done threw ' + e.name + ' ' + e.message));
        "#,
            )
            .unwrap();
        for _ in 0..50 {
            runtime.pump().unwrap();
            runtime.advance_time(1).unwrap();
        }
        assert_eq!(
            runtime.logs(),
            [
                "0.02 0 {\"contextTime\":0,\"performanceTime\":0}",
                "sinkchange [object AudioSinkInfo]",
                "true none",
                "NotFoundError",
                "TypeError",
                "none",
                "TypeError",
                "InvalidStateError",
                "done",
                "sinkchange ",
            ]
        );
    }

    #[test]
    fn decoding_detaches_the_buffer_and_reuse_rejects_both_ways() {
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(
            Document::parse_markup("<p>audio</p>").unwrap(),
        )));
        runtime.set_audio(Some(Rc::new(Pulled::default())), None);
        runtime
            .execute(
                r#"
            const ac = new AudioContext();
            const data = new Uint8Array([0, 1, 2, 3]);
            ac.decodeAudioData(data.buffer).catch(e => console.log('decode ' + e.name));
            console.log('length ' + data.byteLength);
            ac.decodeAudioData(data.buffer, null, e => console.log('callback ' + e.name))
              .catch(e => console.log('reuse ' + e.name));
        "#,
            )
            .unwrap();
        for _ in 0..1000 {
            runtime.pump().unwrap();
            runtime.advance_time(0).unwrap();
            if runtime.logs().len() >= 4 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let mut logs = runtime.logs().to_vec();
        logs.sort();
        assert_eq!(
            logs,
            [
                "callback DataCloneError",
                "decode EncodingError",
                "length 0",
                "reuse DataCloneError",
            ]
        );
    }

    #[test]
    fn analysers_on_parallel_lanes_each_hear_their_own_lane() {
        let device = Rc::new(Pulled::default());
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(
            Document::parse_markup("<p>audio</p>").unwrap(),
        )));
        runtime.set_audio(Some(device.clone()), None);
        runtime
            .execute(
                r#"
                const context = new AudioContext();
                const master = context.createGain();
                master.gain.value = 0.5;
                master.connect(context.destination);
                const lanes = [0.25, 0.75].map(level => {
                    const buffer = context.createBuffer(1, 48000, 48000);
                    buffer.getChannelData(0).fill(level);
                    const source = context.createBufferSource();
                    source.buffer = buffer;
                    const gain = context.createGain();
                    const analyser = context.createAnalyser();
                    analyser.fftSize = 32;
                    source.connect(gain).connect(analyser).connect(master);
                    source.start();
                    return { gain, analyser };
                });
                const heard = () => lanes.map(({ analyser }) => {
                    const samples = new Float32Array(32);
                    analyser.getFloatTimeDomainData(samples);
                    return samples[31];
                }).join();
                "#,
            )
            .unwrap();
        let render = device.0.borrow().clone().unwrap();
        let mut out = vec![0.0; 256];
        render.render(&mut out, 2);
        assert!(out.iter().all(|sample| *sample == 0.5), "{out:?}");
        runtime
            .execute("console.log(heard()); lanes[1].gain.gain.value = 0;")
            .unwrap();
        render.render(&mut out, 2);
        assert!(out.iter().all(|sample| *sample == 0.125), "{out:?}");
        runtime.execute("console.log(heard());").unwrap();
        assert_eq!(runtime.logs(), ["0.25,0.75", "0.25,0"]);
    }

    // a second at half of full volume
    fn tone() -> Vec<u8> {
        let samples = 48_000u32;
        let mut wav =
            b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\xbb\0\0\0\x77\x01\0\x02\0\x10\0data"
                .to_vec();
        wav.extend((samples * 2).to_le_bytes());
        for _ in 0..samples {
            wav.extend(16384i16.to_le_bytes());
        }
        wav
    }

    #[test]
    fn a_context_hears_another_origins_file_only_with_leave_to_read_it() {
        struct Tones;
        impl crate::navigation::ResourceProvider for Tones {
            fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(None)
            }

            fn provide_response(
                &self,
                request: &ResourceRequest,
            ) -> Result<Option<ResourceResponse>, NavigationError> {
                let shared = (request.url().path() == "/shared.wav")
                    .then(|| ("access-control-allow-origin".to_string(), "*".to_string()));
                let headers = shared.into_iter().collect();
                ResourceResponse::new(200, "audio/wav", headers, tone()).map(Some)
            }
        }
        let loudest = |source: &str| {
            let document = Rc::new(RefCell::new(
                Document::parse_markup("<p>audio</p>").unwrap(),
            ));
            let base = AppUrl::parse_web("https://page.test/").unwrap();
            let mut runtime =
                ScriptRuntime::with_resources(document, ResourceBundle::default(), base);
            runtime.set_web_policy(crate::navigation::isolation::PagePolicy::default(), true);
            runtime.resource_provider = Some(Rc::new(Tones));
            let device = Rc::new(Pulled::default());
            runtime.set_audio(Some(device.clone()), None);
            runtime
                .execute(&format!(
                    "const context = new AudioContext();
                    const element = new Audio();
                    {source}
                    context.createMediaElementSource(element).connect(context.destination);
                    element.play();"
                ))
                .unwrap();
            let mut loudest = 0.0f32;
            for _ in 0..400 {
                runtime.pump().unwrap();
                runtime.advance_time(1).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(1));
                let render = device.0.borrow().clone().unwrap();
                let mut out = vec![0.0; 64];
                render.render(&mut out, 2);
                loudest = out
                    .iter()
                    .fold(loudest, |most, sample| most.max(sample.abs()));
            }
            runtime
                .execute("console.log(element.currentTime > 0);")
                .unwrap();
            assert_eq!(runtime.logs().last().unwrap(), "true", "{source}");
            loudest
        };
        let own = loudest("element.src = '/tone.wav';");
        assert!(own > 0.4, "{own}");
        assert_eq!(loudest("element.src = 'https://other.test/tone.wav';"), 0.0);
        let shared = "element.crossOrigin = 'anonymous';
            element.src = 'https://other.test/shared.wav';";
        assert!(loudest(shared) > 0.4);
    }

    #[test]
    fn captured_media_elements_play_through_the_graph() {
        let wav = tone();
        let mut resources = ResourceBundle::default();
        resources.insert("/tone.wav", "audio/wav", wav).unwrap();
        let document = Rc::new(RefCell::new(
            Document::parse_markup("<p>audio</p>").unwrap(),
        ));
        let base = AppUrl::parse("https://app.ceri.invalid/").unwrap();
        let mut runtime = ScriptRuntime::with_resources(document, resources, base);
        let device = Rc::new(Pulled::default());
        runtime.set_audio(Some(device.clone()), None);
        runtime
            .execute(
                r#"
                const context = new AudioContext();
                const element = new Audio("/tone.wav");
                const node = context.createMediaElementSource(element);
                const gain = context.createGain();
                gain.gain.value = 0.5;
                node.connect(gain).connect(context.destination);
                console.log([node.numberOfInputs, node.mediaElement === element,
                    node instanceof MediaElementAudioSourceNode].join());
                try { context.createMediaElementSource(element); } catch (error) { console.log(error.name); }
                try { context.createMediaElementSource({}); } catch (error) { console.log(error.name); }
                element.play();
                "#,
            )
            .unwrap();
        assert_eq!(
            runtime.logs(),
            ["0,true,true", "InvalidStateError", "TypeError"]
        );
        let heard = |runtime: &mut ScriptRuntime, wanted: f32| {
            (0..2000).any(|_| {
                runtime.pump().unwrap();
                runtime.advance_time(1).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(1));
                // the element never opens speakers of its own, so this stays the context
                let render = device.0.borrow().clone().unwrap();
                let mut out = vec![0.0; 64];
                render.render(&mut out, 2);
                out.iter().all(|sample| (sample - wanted).abs() < 0.001)
            })
        };
        assert!(heard(&mut runtime, 0.25));
        runtime.execute("element.pause();").unwrap();
        assert!(heard(&mut runtime, 0.0));
    }

    #[test]
    fn decoded_buffers_play_through_gain_to_the_device_and_end() {
        let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x80\xbb\0\0\0\xee\x02\0\x04\0\x10\0data\x10\0\0\0".to_vec();
        for _ in 0..4 {
            wav.extend(16384i16.to_le_bytes());
            wav.extend((-16384i16).to_le_bytes());
        }
        let bytes = wav.iter().map(u8::to_string).collect::<Vec<_>>().join(",");
        let device = Rc::new(Pulled::default());
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(
            Document::parse_markup("<p>audio</p>").expect("document should parse"),
        )));
        runtime.set_audio(Some(device.clone()), None);
        runtime
            .execute(&format!(
                r#"
                const context = new AudioContext();
                const master = context.createGain();
                console.log(master.connect(context.destination) === context.destination);
                master.gain.value = 0.5;
                context.onstatechange = () => console.log("statechange " + context.state);
                console.log([context.state, context.sampleRate, context.destination.numberOfInputs,
                    master.gain.defaultValue, master.context === context, String(context),
                    context instanceof BaseAudioContext, master instanceof AudioNode].join());
                context.decodeAudioData(new Uint8Array([{bytes}]).buffer).then(buffer => {{
                    (() => {{
                        const data = buffer.getChannelData(0);
                        console.log(["decoded", buffer.numberOfChannels, buffer.length, buffer.sampleRate,
                            buffer.duration, data[1], data === buffer.getChannelData(0)].join());
                        data[0] = 1;
                    }})();
                    const source = context.createBufferSource();
                    source.buffer = buffer;
                    source.connect(master);
                    source.onended = () => {{
                        console.log("ended " + Math.round(context.currentTime * 48000));
                        context.close().then(() => console.log("closed " + context.state));
                    }};
                    source.start(0, 0);
                    try {{ source.start(); }} catch (error) {{ console.log(error.name); }}
                    try {{ source.buffer = buffer; }} catch (error) {{ console.log(error.name); }}
                }});
                context.decodeAudioData(new ArrayBuffer(4)).catch(error => console.log("failed " + error.name));
                try {{ context.createBuffer(0, 1, 48000); }} catch (error) {{ console.log(error.name); }}
                try {{ new GainNode({{}}); }} catch (error) {{ console.log(error.name); }}
                "#
            ))
            .expect("audio script should run");
        for _ in 0..5000 {
            runtime.pump().expect("audio pump should run");
            if runtime.logs().len() >= 8 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // the two decodes settle in whichever order their threads finish
        let failed = runtime
            .logs()
            .iter()
            .position(|line| line == "failed EncodingError")
            .expect("the bad buffer should fail to decode");
        let mut logs = runtime.logs()[..8].to_vec();
        logs.remove(failed);
        assert_eq!(
            logs,
            [
                "true",
                "running,48000,1,1,true,[object AudioContext],true,true",
                "NotSupportedError",
                "TypeError",
                "decoded,2,4,48000,0.00008333333333333333,0.5,true",
                "InvalidStateError",
                "InvalidStateError",
            ]
        );
        let render = device
            .0
            .borrow()
            .clone()
            .expect("the context should open the device");
        let mut out = vec![0.0; 12];
        render.render(&mut out, 2);
        assert_eq!(
            out,
            [
                0.5, -0.25, 0.25, -0.25, 0.25, -0.25, 0.25, -0.25, 0.0, 0.0, 0.0, 0.0
            ]
        );
        runtime.pump().expect("audio pump should run");
        runtime.advance_time(0).expect("tasks should run");
        assert_eq!(
            runtime.logs()[8..],
            ["ended 128", "closed closed", "statechange closed"]
        );
        let views = runtime
            .audio
            .objects
            .values()
            .filter_map(|object| match object {
                AudioObject::Buffer(buffer) => Some(buffer.views.iter().flatten().count()),
                _ => None,
            });
        assert_eq!(
            views.sum::<usize>(),
            0,
            "channel views go once script lets go"
        );
    }

    #[test]
    fn worklet_host_drop_exits_promptly_when_queue_is_full_or_idle() {
        // full queue with an extra live tx clone must not deadlock join
        let host =
            WorkletHost::spawn(48_000, PagePolicy::packaged()).expect("spawn full-queue host");
        let held_tx = host.tx.clone();
        let (busy_tx, _busy_rx) = channel();
        let _ = host.tx.try_send(WorkletCommand::AddModule {
            source: "let s = 0; for (let i = 0; i < 200000; i++) s += i;".to_string(),
            reply: busy_tx,
        });
        let mut hit_full = false;
        for id in 0..1024u64 {
            match host.tx.try_send(WorkletCommand::PostToProcessor {
                id,
                message: CloneValue::Undefined,
            }) {
                Ok(()) => {}
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    hit_full = true;
                    break;
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    panic!("worklet thread disconnected unexpectedly");
                }
            }
        }
        assert!(hit_full, "expected bounded worklet channel to fill");
        let (done_tx, done_rx) = channel();
        let dropper = std::thread::spawn(move || {
            drop(host);
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("full-queue WorkletHost::drop must not deadlock");
        dropper.join().expect("dropper thread");
        drop(held_tx);

        // idle worker parked in recv with an extra live tx clone must also exit promptly
        let idle = WorkletHost::spawn(48_000, PagePolicy::packaged()).expect("spawn idle host");
        let idle_tx = idle.tx.clone();
        let (ack_tx, ack_rx) = channel();
        idle.tx
            .send(WorkletCommand::AddModule {
                source: String::new(),
                reply: ack_tx,
            })
            .expect("send addModule");
        ack_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("addModule reply")
            .expect("empty module succeeds");
        let (done_tx, done_rx) = channel();
        let dropper = std::thread::spawn(move || {
            drop(idle);
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("idle WorkletHost::drop must not deadlock");
        dropper.join().expect("idle dropper thread");
        drop(idle_tx);
    }

    #[test]
    fn buffers_too_large_for_memory_are_refused() {
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(
            Document::parse_markup("<p>audio</p>").expect("document should parse"),
        )));
        runtime
            .execute(
                r#"
                const context = new OfflineAudioContext(1, 1, 48000);
                for (const make of [
                    () => context.createBuffer(32, 4294967295, 48000),
                    () => new OfflineAudioContext(32, 4294967295, 48000),
                ]) {
                    try { make(); console.log("made"); } catch (error) { console.log(error.name); }
                }
                "#,
            )
            .expect("audio script should run");
        assert_eq!(runtime.logs(), ["NotSupportedError", "NotSupportedError"]);
    }
}
