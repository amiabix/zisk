//! Executor pieces of `dot_f32`: counter, planner, collector and instance. A call takes
//! `dot_f32_rows(n / 2)` rows, so the counter records each call's rows and the planner packs
//! whole calls, in order, into instances of `NUM_ROWS` rows. The vectors arrive as data_ext, which
//! is why this is wired like `jump_dest` and not through `zisk_precompile!`.

use std::{any::Any, collections::HashMap, marker::PhantomData, ops::Add, sync::Arc};

use proofman_common::{ProofCtx, SetupCtx};
use proofman_fields::PrimeField64;
use zisk_common::{
    BusDevice, BusDeviceMetrics, BusDeviceMode, BusId, CheckPoint, ChunkId, CollectSkipper,
    ComponentBuilder, ComponentPlanBuilder, Instance, InstanceCtx, InstanceType, Metrics,
    PayloadType, Plan, Planner, StatsType, WitnessResult, B, OPERATION_BUS_ID, OP_TYPE, STEP,
};
use zisk_core::ZiskOperationType;
use zisk_pil::{DotF32Trace, DotF32TraceRow, DotF32TraceRowPacked, ZISK_AIRGROUP_ID};
use zisk_precomp_common::{MemProcessor, PrecompileMemInputs};

use crate::{dot_f32_rows, DotF32Input, DotF32SM};

/// Collect windows of one instance: per chunk, the calls to take and how many to skip first.
pub type DotF32Windows = HashMap<ChunkId, (u64, CollectSkipper)>;

/// Packs whole calls, in chunk order, into instances of `capacity` rows. `chunks` gives each
/// chunk's calls as rows per call.
pub fn plan_dot_f32(chunks: &[(ChunkId, &[u32])], capacity: u64) -> Vec<DotF32Windows> {
    let mut plans = vec![];
    let (mut scope, mut used) = (DotF32Windows::new(), 0u64);
    for &(chunk, rows) in chunks {
        let (mut skip, mut count) = (0u64, 0u64);
        for &r in rows {
            assert!(r as u64 <= capacity, "dot_f32: a call of {r} rows exceeds an instance");
            if used + r as u64 > capacity {
                if count > 0 {
                    scope.insert(chunk, (count, CollectSkipper::new(skip)));
                }
                plans.push(std::mem::take(&mut scope));
                (skip, count, used) = (skip + count, 0, 0);
            }
            used += r as u64;
            count += 1;
        }
        if count > 0 {
            scope.insert(chunk, (count, CollectSkipper::new(skip)));
        }
    }
    if !scope.is_empty() {
        plans.push(scope);
    }
    plans
}

fn is_dot_f32(data: &[u64]) -> bool {
    data[OP_TYPE] == ZiskOperationType::DotF32 as u64
}

pub struct DotF32Manager<F: PrimeField64> {
    sm: Arc<DotF32SM<F>>,
}

impl<F: PrimeField64> DotF32Manager<F> {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { sm: DotF32SM::new() })
    }
}

impl<F: PrimeField64> ComponentPlanBuilder<F> for DotF32Manager<F> {
    type Counter = DotF32CounterInputGen<F>;
    fn counter(is_asm: bool) -> Self::Counter {
        DotF32CounterInputGen::new(if is_asm {
            BusDeviceMode::CounterAsm
        } else {
            BusDeviceMode::Counter
        })
    }
    fn planner(_: bool) -> Box<dyn Planner> {
        Box::new(DotF32Planner::<F>(PhantomData))
    }
}

impl<F: PrimeField64> ComponentBuilder<F> for DotF32Manager<F> {
    fn build_instance(&self, ictx: InstanceCtx) -> Box<dyn Instance<F>> {
        assert_eq!(ictx.plan.air_id, DotF32Trace::<()>::AIR_ID);
        Box::new(DotF32Instance { sm: self.sm.clone(), ictx })
    }
}

pub struct DotF32Planner<F>(PhantomData<F>);

impl<F: PrimeField64> Planner for DotF32Planner<F> {
    fn plan(&self, counters: Vec<(ChunkId, Box<dyn BusDeviceMetrics>)>) -> Vec<Plan> {
        let mut chunks: Vec<(ChunkId, &[u32])> = counters
            .iter()
            .map(|(chunk_id, counter)| {
                let rows = &Metrics::as_any(&**counter)
                    .downcast_ref::<DotF32CounterInputGen<F>>()
                    .expect("DotF32Planner got a counter that is not a DotF32 one")
                    .rows;
                (*chunk_id, rows.as_slice())
            })
            .collect();
        chunks.sort_by_key(|(chunk_id, _)| *chunk_id);
        plan_dot_f32(&chunks, DotF32Trace::<()>::NUM_ROWS as u64)
            .into_iter()
            .map(|windows| {
                Plan::new(
                    ZISK_AIRGROUP_ID,
                    DotF32Trace::<()>::AIR_ID,
                    None,
                    InstanceType::Instance,
                    CheckPoint::Multiple(windows.keys().cloned().collect()),
                    Some(Box::new(windows)),
                )
            })
            .collect()
    }
}

pub struct DotF32Instance<F: PrimeField64> {
    sm: Arc<DotF32SM<F>>,
    ictx: InstanceCtx,
}

impl<F: PrimeField64> DotF32Instance<F> {
    pub fn build_dot_f32_collector(&self, chunk_id: ChunkId) -> DotF32Collector {
        let windows =
            self.ictx.plan.meta.as_ref().unwrap().downcast_ref::<DotF32Windows>().unwrap();
        let (count, skip) = windows[&chunk_id];
        DotF32Collector { inputs: Vec::with_capacity(count as usize), count, skip }
    }
}

impl<F: PrimeField64> Instance<F> for DotF32Instance<F> {
    fn compute_witness(
        &self,
        _: &ProofCtx<F>,
        setup: &SetupCtx<F>,
        mut collectors: Vec<(usize, Box<dyn BusDevice<PayloadType>>)>,
        buffer: Vec<F>,
        packed: bool,
    ) -> WitnessResult<F> {
        collectors.sort_by_key(|(chunk, _)| *chunk);
        let inputs: Vec<Vec<DotF32Input>> = collectors
            .into_iter()
            .map(|(_, c)| {
                let c = c.as_any().downcast::<DotF32Collector>().unwrap();
                assert_eq!(c.inputs.len() as u64, c.count, "missing DotF32 calls");
                c.inputs
            })
            .collect();
        const ROWS: usize = DotF32Trace::<()>::NUM_ROWS;
        const AIR: usize = DotF32Trace::<()>::AIR_ID;
        Ok(Some(if packed {
            self.sm.compute_witness::<DotF32TraceRowPacked<F>, ROWS, AIR>(setup, &inputs, buffer)?
        } else {
            self.sm.compute_witness::<DotF32TraceRow<F>, ROWS, AIR>(setup, &inputs, buffer)?
        }))
    }
    fn check_point(&self) -> &CheckPoint {
        &self.ictx.plan.check_point
    }
    fn instance_type(&self) -> InstanceType {
        InstanceType::Instance
    }
    fn stats_type(&self) -> StatsType {
        StatsType::Precompiled
    }
    fn build_inputs_collector(&self, chunk: ChunkId) -> Option<Box<dyn BusDevice<PayloadType>>> {
        Some(Box::new(self.build_dot_f32_collector(chunk)))
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub struct DotF32Collector {
    inputs: Vec<DotF32Input>,
    count: u64,
    skip: CollectSkipper,
}

impl DotF32Collector {
    pub fn process_data(&mut self, bus_id: &BusId, data: &[u64], data_ext: &[u64]) -> bool {
        debug_assert_eq!(*bus_id, OPERATION_BUS_ID);
        if !is_dot_f32(data) || self.inputs.len() as u64 == self.count || self.skip.should_skip() {
            return true;
        }
        self.inputs.push(DotF32Input::new(data, data_ext).unwrap_or_else(|e| panic!("{e}")));
        true
    }
}

impl BusDevice<PayloadType> for DotF32Collector {
    fn as_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

pub struct DotF32CounterInputGen<F> {
    /// Rows of each call, in order.
    rows: Vec<u32>,
    mode: BusDeviceMode,
    _phantom: PhantomData<F>,
}

impl<F: PrimeField64> DotF32CounterInputGen<F> {
    pub fn new(mode: BusDeviceMode) -> Self {
        Self { rows: vec![], mode, _phantom: PhantomData }
    }

    pub fn process_data<P: MemProcessor>(
        &mut self,
        bus_id: &BusId,
        data: &[u64],
        data_ext: &[u64],
        mem: &mut P,
    ) -> bool {
        debug_assert_eq!(*bus_id, OPERATION_BUS_ID);
        if !is_dot_f32(data) {
            return true;
        }
        let full = [data, data_ext].concat();
        match self.mode {
            BusDeviceMode::Counter => {
                self.measure(&full);
                DotF32SM::<F>::generate(data[B] as u32, data[STEP], &full, true, mem);
            }
            BusDeviceMode::CounterAsm => self.measure(&full),
            BusDeviceMode::InputGenerator => {
                if !DotF32SM::<F>::should_skip(data[B] as u32, &full, mem) {
                    DotF32SM::<F>::generate(data[B] as u32, data[STEP], &full, false, mem);
                }
            }
        }
        true
    }
}

impl<F: PrimeField64> Metrics for DotF32CounterInputGen<F> {
    /// Records a call's rows, rejecting at once any call the air cannot prove.
    fn measure(&mut self, data: &[u64]) {
        let (header, ext) = data.split_at(zisk_common::OPERATION_BUS_DOT_F32_DATA_SIZE);
        let input = DotF32Input::new(header, ext).unwrap_or_else(|e| panic!("{e}"));
        self.rows.push(dot_f32_rows(input.x.len()) as u32);
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl<F> Add for DotF32CounterInputGen<F> {
    type Output = Self;
    fn add(mut self, other: Self) -> Self {
        self.rows.extend(other.rows);
        self
    }
}

impl<F: PrimeField64> BusDevice<u64> for DotF32CounterInputGen<F> {
    fn as_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}
