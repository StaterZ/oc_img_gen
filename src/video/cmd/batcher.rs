use std::{cell::Cell, collections::{HashMap, hash_map::{Entry, OccupiedEntry}}, ops::Deref, rc::Rc};
use all_asserts::*;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use itertools::Itertools;
use num::traits::ConstZero;

use crate::{math::*, encoder::cli::Accelerator as AcceleratorKind};
use super::{TermFrame, Renderer, TermPixel, TermChar, super::{Image, oc_color::{PackedColor, formatters::Formatter}}};

#[derive(Debug, Clone)]
struct Batch {
	pub kind: BatchKind,
	pub pos: Point<usize>,
	pub bg: PackedColor,
	pub fg: PackedColor,
	pub chars: String,
}

impl Batch {
	fn flip(&self) -> Self {
		debug_assert_ne!(self.kind, BatchKind::Unique);

		let chars = self.chars
			.chars()
			.map(|c| char::from(TermChar::from(c)
				.flip()
				.unwrap()))
			.join("");

		Self {
			kind: self.kind,
			pos: self.pos,
			bg: self.fg,
			fg: self.bg,
			chars,
		}
	}
	
	fn draw_with_state(&self, renderer: &mut impl Renderer, state: &mut RenderState) {
		let usage = self.kind.get_color_usage();
		if usage.using_bg {
			renderer.set_background(self.bg);
			state.bg = Some(self.bg);
		}
		if usage.using_fg {
			renderer.set_foreground(self.fg);
			state.fg = Some(self.fg);
		}
		renderer.set(&self.pos, &self.chars);
	}
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum BatchKind {
	Unique,
	Flippable,
	BgOnly,
	FgOnly,
}

impl BatchKind {
	pub fn is_single_color(&self) -> bool {
		matches!(self, BatchKind::BgOnly | BatchKind::FgOnly)
	}

	pub fn get_color_usage(&self) -> BatchColorUsage {
		BatchColorUsage {
			using_bg: *self != BatchKind::FgOnly,
			using_fg: *self != BatchKind::BgOnly,
		}
	}
}

struct BatchColorUsage {
	using_bg: bool,
	using_fg: bool,
}

struct CondMatches {
	perfect: bool,
	flipped: bool,
	insert: bool,
}

struct RenderState {
	bg: Option<PackedColor>,
	fg: Option<PackedColor>,
}

impl RenderState {
	fn new() -> Self {
		Self {
			bg: None,
			fg: None,
		}
	}
}

#[derive(Clone)]
struct BucketBatch {
	batch: Batch,
	is_dead: Cell<bool>,
}

impl BucketBatch {
	pub fn new(batch: Batch) -> Self {
		Self {
			batch,
			is_dead: Cell::new(false),
		}
	}
}

impl Deref for BucketBatch {
	type Target = Batch;

	fn deref(&self) -> &Self::Target {
		&self.batch
	}
}

type Bucket = Vec<Rc<BucketBatch>>;
type ColorTable = HashMap<Option<PackedColor>, HashMap<Option<PackedColor>, Bucket>>;
struct Accelerator {
	bg_to_fgs: ColorTable,
	fg_to_bgs: ColorTable,
}

impl Accelerator {
	pub fn new() -> Self {
		Self {
			bg_to_fgs: ColorTable::new(),
			fg_to_bgs: ColorTable::new(),
		}
	}

	pub fn is_empty(&self) -> bool {
		debug_assert_eq!(self.bg_to_fgs.len(), self.fg_to_bgs.len());
		self.bg_to_fgs.is_empty()
	}

	pub fn push(&mut self, batch: &Rc<BucketBatch>) {
		let bg = (batch.kind != BatchKind::FgOnly).then_some(batch.bg);
		let fg = (batch.kind != BatchKind::BgOnly).then_some(batch.fg);

		self.get_bg_to_fgs(bg, fg).push(batch.clone());
		self.get_fg_to_bgs(fg, bg).push(batch.clone());

		if batch.kind != BatchKind::Unique {
			self.get_bg_to_fgs(fg, bg).push(batch.clone());
			self.get_fg_to_bgs(bg, fg).push(batch.clone());
		}
	}

	fn get_bg_to_fgs(&mut self, bg: Option<PackedColor>, fg: Option<PackedColor>) -> &mut Bucket {
		Self::get(&mut self.bg_to_fgs, bg, fg)
	}

	fn get_fg_to_bgs(&mut self, fg: Option<PackedColor>, bg: Option<PackedColor>) -> &mut Bucket {
		Self::get(&mut self.fg_to_bgs, fg, bg)
	}

	fn get(color_table: &mut ColorTable, k0: Option<PackedColor>, k1: Option<PackedColor>) -> &mut Bucket {
		color_table
			.entry(k0)
			.or_insert_with(HashMap::new)
			.entry(k1)
			.or_insert_with(Bucket::new)
	}
	
	fn draw(mut self, renderer: &mut impl Renderer) {
		let mut state = RenderState::new();
		while let Some(bucket) = self.pop_best_bucket(&state) {
			for batch in bucket {
				if batch.is_dead.get() { continue; }

				batch.draw_with_state(renderer, &mut state);
				batch.is_dead.set(true);
			}
		}
	}
	
	fn pop_best_bucket(&mut self, state: &RenderState) -> Option<Bucket> {
		fn unwrap_entry<'a, K, V>(entry: Entry<'a, K, V>) -> OccupiedEntry<'a, K, V> {
			match entry {
				Entry::Occupied(occupied_entry) => occupied_entry,
				Entry::Vacant(_vacant_entry) => panic!("called `unwrap_entry()` on a `Vacant` value"),
			}
		}
		fn get_next_entry<V>(map: &mut HashMap<Option<PackedColor>, V>) -> Option<OccupiedEntry<'_, Option<PackedColor>, V>> {
			map.keys().next().copied().map(|k| unwrap_entry(map.entry(k)))
		}
		fn pop_next_entry<V>(map: &mut HashMap<Option<PackedColor>, V>) -> Option<V> {
			map.keys().next().copied().map(|k| map.remove(&k).unwrap())
		}

		if let Entry::Occupied(mut fgs) = self.bg_to_fgs.entry(state.bg) {
			let bucket = if let Entry::Occupied(bucket) = fgs.get_mut().entry(state.fg) {
				Some(bucket.remove())
			} else if let Entry::Occupied(bucket) = fgs.get_mut().entry(None) {
				Some(bucket.remove())
			} else {
				pop_next_entry(fgs.get_mut())
			};

			if fgs.get().is_empty() {
				fgs.remove();
			}
			bucket
		} else if let Entry::Occupied(mut bgs) = self.fg_to_bgs.entry(state.fg) {
			let bucket = if let Entry::Occupied(bucket) = bgs.get_mut().entry(None) {
				Some(bucket.remove())
			} else {
				pop_next_entry(bgs.get_mut())
			};

			if bgs.get().is_empty() {
				bgs.remove();
			}
			bucket
		} else {
			let mut fgs = get_next_entry(&mut self.bg_to_fgs)?;
			let bucket = pop_next_entry(fgs.get_mut());
			if fgs.get().is_empty() {
				fgs.remove();
			}
			bucket
		}
	}
}

/// batches that set the same colors. an optimal order draws them back to back, as the ones after the first change no colors
struct ColorGroup {
	bg: Option<PackedColor>,
	fg: Option<PackedColor>,
	batches: Vec<Batch>,
}

/// draws the batches in the order with the fewest color changes: an exact (optimal) traveling salesman path, where going
/// to a batch costs the colors it has to change. as a batch that sets one color keeps the other, the cost depends on all
/// the colors set so far, so this solves it through its structure instead of as a plain tsp:
/// - batches with the same colors are one group, drawn back to back. the ones after the first change nothing
/// - a group that sets both colors is an edge between its background and its foreground in a bipartite graph. after
///   drawing it, the state is its two colors. drawing the next one costs 1 if they share a color, else 2. so with E edges,
///   an order costs E plus the number of runs of edges where each shares a color with the one before. the fewest runs is
///   a minimum path cover of the line graph, solved per connected component with a branch and bound search
/// - a group that sets one color is free right after an edge with that color, else it costs 1 wherever it goes
///
/// the path cover is np-hard, so the search is exponential in the worst case. it stops as soon as it meets its lower
/// bound, which a greedy first try usually does. else it searches until it has proven the best order, which on detailed
/// frames can take very long
struct ExactAccelerator {
	groups: Vec<ColorGroup>,
}

impl ExactAccelerator {
	pub fn new(batches: Vec<Batch>) -> Self {
		let mut groups = Vec::<ColorGroup>::new();
		let mut group_ids = HashMap::new();
		for batch in batches {
			let usage = batch.kind.get_color_usage();
			let bg = usage.using_bg.then_some(batch.bg);
			let fg = usage.using_fg.then_some(batch.fg);
			let id = *group_ids.entry((bg, fg)).or_insert_with(|| {
				groups.push(ColorGroup { bg, fg, batches: Vec::new() });
				groups.len() - 1
			});
			groups[id].batches.push(batch);
		}
		Self { groups }
	}

	fn draw(self, renderer: &mut impl Renderer, progress: Option<&MultiProgress>) {
		let mut state = RenderState::new();
		let order = self.solve(progress);
		debug_assert_eq!(order.len(), self.groups.len());
		let mut groups = self.groups.into_iter().map(Some).collect_vec();
		for id in order {
			for batch in groups[id].take().unwrap().batches {
				batch.draw_with_state(renderer, &mut state);
			}
		}
	}

	/// the group order with the fewest color changes
	fn solve(&self, progress: Option<&MultiProgress>) -> Vec<usize> {
		let (edges, singles): (Vec<usize>, Vec<usize>) = (0..self.groups.len())
			.partition(|&id| self.groups[id].bg.is_some() && self.groups[id].fg.is_some());

		//split the edges by connected component. a background color is vertex 0..256, a foreground color 256..512
		let vertices = |id: usize| {
			let group = &self.groups[id];
			(group.bg.unwrap().0 as usize, 256 + group.fg.unwrap().0 as usize)
		};
		fn find(parents: &mut [usize], mut v: usize) -> usize {
			while parents[v] != v {
				parents[v] = parents[parents[v]];
				v = parents[v];
			}
			v
		}
		let mut parents = (0..512).collect_vec();
		for &id in &edges {
			let (bg, fg) = vertices(id);
			let (bg, fg) = (find(&mut parents, bg), find(&mut parents, fg));
			parents[bg] = fg;
		}
		let mut components = HashMap::<usize, Vec<usize>>::new();
		for &id in &edges {
			let root = find(&mut parents, vertices(id).0);
			components.entry(root).or_default().push(id);
		}

		let mut edge_order = Vec::with_capacity(edges.len());
		for component in components.into_values().sorted_by_key(|component| component[0]) {
			let ends = component.iter().map(|&id| vertices(id)).collect_vec();
			edge_order.extend(min_line_path_cover(&ends, progress).into_iter().map(|i| component[i]));
		}

		//a single color group goes right after the first edge with its color, where it changes nothing. the rest go last
		let mut pending_bgs = HashMap::<PackedColor, usize>::new();
		let mut pending_fgs = HashMap::<PackedColor, usize>::new();
		for &id in &singles {
			let group = &self.groups[id];
			match (group.bg, group.fg) {
				(Some(bg), None) => pending_bgs.insert(bg, id),
				(None, Some(fg)) => pending_fgs.insert(fg, id),
				_ => unreachable!(),
			};
		}
		let mut order = Vec::with_capacity(self.groups.len());
		for id in edge_order {
			order.push(id);
			let group = &self.groups[id];
			order.extend(pending_bgs.remove(&group.bg.unwrap()));
			order.extend(pending_fgs.remove(&group.fg.unwrap()));
		}
		order.extend(singles.into_iter().filter(|id| {
			let group = &self.groups[*id];
			group.bg.is_some_and(|bg| pending_bgs.contains_key(&bg)) || group.fg.is_some_and(|fg| pending_fgs.contains_key(&fg))
		}));
		order
	}
}

/// the order of the edges of a connected graph that splits into the fewest runs where each edge shares a vertex with the
/// one before it, which is a minimum path cover of the line graph. depth first branch and bound, without recursion as
/// the paths can be long
fn min_line_path_cover(ends: &[(usize, usize)], progress: Option<&MultiProgress>) -> Vec<usize> {
	let num_edges = ends.len();
	let mut by_vertex = HashMap::<usize, Vec<usize>>::new();
	for (edge, &(a, b)) in ends.iter().enumerate() {
		by_vertex.entry(a).or_default().push(edge);
		by_vertex.entry(b).or_default().push(edge);
	}
	let neighbors = ends.iter().enumerate().map(|(edge, &(a, b))| by_vertex[&a]
		.iter()
		.chain(&by_vertex[&b])
		.copied()
		.filter(|&other| other != edge)
		.collect_vec()
	).collect_vec();

	struct Search<'a> {
		ends: &'a [(usize, usize)],
		neighbors: &'a [Vec<usize>],
		used: Vec<bool>,
		/// how many unused edges each vertex has
		vertex_degrees: HashMap<usize, usize>,
		/// a hash of the used edges, xor of a random key per edge
		hash: u128,
		keys: Vec<u128>,
		/// how many unused neighbors each edge has
		degrees: Vec<usize>,
		/// how many unused edges have 0 and 1 unused neighbors
		num_isolated: usize,
		num_leaves: usize,
		num_unused: usize,
		/// breaks ties between candidates with as many unused neighbors, so each try goes another way
		salt: u64,
	}

	fn mix(mut z: u64) -> u64 {
		z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
		z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
		z ^ (z >> 31)
	}

	impl Search<'_> {
		fn order_key(&self, edge: usize) -> (usize, u64) {
			(self.degrees[edge], mix(edge as u64 ^ self.salt))
		}

		fn count(&mut self, degree: usize, delta: isize) {
			match degree {
				0 => self.num_isolated = self.num_isolated.wrapping_add_signed(delta),
				1 => self.num_leaves = self.num_leaves.wrapping_add_signed(delta),
				_ => {},
			}
		}

		fn set_used(&mut self, edge: usize, used: bool) {
			debug_assert_ne!(self.used[edge], used);
			self.used[edge] = used;
			self.hash ^= self.keys[edge];
			let delta = if used { -1 } else { 1 };
			let (a, b) = self.ends[edge];
			for vertex in [a, b] {
				let degree = self.vertex_degrees.get_mut(&vertex).unwrap();
				*degree = degree.wrapping_add_signed(delta);
			}
			self.count(self.degrees[edge], delta);
			self.num_unused = self.num_unused.wrapping_add_signed(delta);
			for &other in self.neighbors[edge].iter() {
				if self.used[other] { continue; }
				self.count(self.degrees[other], -1);
				self.degrees[other] = self.degrees[other].wrapping_add_signed(delta);
				self.count(self.degrees[other], 1);
			}
		}

		/// the fewest new paths the unused edges need. an edge with no unused neighbors is a path of its own, and one
		/// with a single unused neighbor ends a path. the open path can take one of them as its next edge
		fn new_paths_bound(&self, is_open: bool) -> usize {
			if self.num_unused == 0 { return 0; }
			let bound = self.num_isolated + self.num_leaves.div_ceil(2);
			if is_open { bound.saturating_sub(1) } else { bound.max(1) }
		}

		/// where a new path may start. an edge with 0 or 1 unused neighbors has to end a path, and the paths can go in any
		/// order and either way, so starting at one of them loses nothing
		fn starts(&self) -> Vec<usize> {
			let unused = (0..self.used.len()).filter(|&edge| !self.used[edge]);
			if self.num_isolated + self.num_leaves > 0 {
				unused.min_by_key(|&edge| self.order_key(edge)).into_iter().collect()
			} else {
				self.without_twins(unused.sorted_by_key(|&edge| self.order_key(edge)))
			}
		}

		/// two unused edges on one vertex, whose other vertices have no other unused edges, have the same neighbors.
		/// swapping them in any order gives an order as good, so only one of them needs trying
		fn without_twins(&self, edges: impl Iterator<Item = usize>) -> Vec<usize> {
			let mut seen = Vec::new();
			edges.filter(|&edge| {
				let (a, b) = self.ends[edge];
				let shared = if self.vertex_degrees[&a] == 1 { Some(b) } else if self.vertex_degrees[&b] == 1 { Some(a) } else { None };
				match shared {
					Some(vertex) if seen.contains(&vertex) => false,
					Some(vertex) => { seen.push(vertex); true },
					None => true,
				}
			}).collect()
		}

		/// the unused neighbors to go to next, fewest unused neighbors first
		fn nexts(&self, edge: usize) -> Vec<usize> {
			self.without_twins(self.neighbors[edge]
				.iter()
				.copied()
				.filter(|&other| !self.used[other])
				.sorted_by_key(|&other| self.order_key(other)))
		}
	}

	struct Level {
		candidates: Vec<usize>,
		next: usize,
		is_new_path: bool,
		chosen: Option<usize>,
	}

	struct Best {
		lower_bound: usize,
		paths: usize,
		order: Vec<usize>,
	}

	/// a depth first search from scratch, that stops after `budget` steps. returns if it searched everything it had to
	fn run(search: &mut Search, best: &mut Best, budget: Option<usize>, use_seen: bool, progress: Option<&ProgressBar>) -> bool {
		//states already searched in this run. it only prunes, so stopping to add to it when full keeps the result exact
		const MAX_SEEN: usize = 1 << 22;
		let mut seen = HashMap::<(u128, usize), usize>::new();

		let mut order = Vec::with_capacity(search.used.len());
		let mut num_paths = 0;
		let mut num_steps = 0;
		let mut levels = vec![Level { candidates: search.starts(), next: 0, is_new_path: true, chosen: None }];
		let mut is_complete = true;
		while let Some(level) = levels.last_mut() {
			if let Some(edge) = level.chosen.take() {
				search.set_used(edge, false);
				order.pop();
				num_paths -= level.is_new_path as usize;
			}
			num_steps += 1;
			if let Some(progress) = progress && num_steps % (1 << 16) == 0 {
				progress.set_message(progress_message(search.used.len(), best, num_steps));
			}
			if budget.is_some_and(|budget| num_steps > budget) {
				is_complete = false;
				break;
			}
			let Some(&edge) = level.candidates.get(level.next) else {
				levels.pop();
				continue;
			};
			level.next += 1;
			level.chosen = Some(edge);
			let is_new_path = level.is_new_path;
			search.set_used(edge, true);
			order.push(edge);
			num_paths += is_new_path as usize;

			if search.num_unused == 0 {
				if num_paths < best.paths {
					best.paths = num_paths;
					best.order = order.clone();
					if let Some(progress) = progress {
						progress.set_message(progress_message(search.used.len(), best, num_steps));
					}
					if best.paths == best.lower_bound { break; }
				}
				continue;
			}
			if num_paths + search.new_paths_bound(true) >= best.paths { continue; }
			//the same edges used, ending on the same edge, was already searched with as few paths
			if use_seen {
				let len = seen.len();
				match seen.entry((search.hash, edge)) {
					Entry::Occupied(entry) if *entry.get() <= num_paths => continue,
					Entry::Occupied(mut entry) => { entry.insert(num_paths); },
					Entry::Vacant(entry) => if len < MAX_SEEN { entry.insert(num_paths); },
				}
			}

			//going on to a neighbor is never worse than ending the path: the path the neighbor is on in a better cover
			//splits at it and the part from it on joins this one, which keeps the count
			let nexts = search.nexts(edge);
			levels.push(if nexts.is_empty() {
				Level { candidates: search.starts(), next: 0, is_new_path: true, chosen: None }
			} else {
				Level { candidates: nexts, next: 0, is_new_path: false, chosen: None }
			});
		}
		//leave every edge unused for the next run
		for level in levels {
			if let Some(edge) = level.chosen {
				search.set_used(edge, false);
			}
		}
		is_complete || best.paths == best.lower_bound
	}

	let degrees = neighbors.iter().map(|neighbors| neighbors.len()).collect_vec();
	let keys = (0..num_edges as u64).map(|edge| (mix(2 * edge + 1) as u128) << 64 | mix(2 * edge + 2) as u128).collect();
	let mut search = Search {
		ends,
		neighbors: &neighbors,
		vertex_degrees: by_vertex.iter().map(|(&vertex, edges)| (vertex, edges.len())).collect(),
		hash: 0,
		keys,
		used: vec![false; num_edges],
		num_isolated: degrees.iter().filter(|&&degree| degree == 0).count(),
		num_leaves: degrees.iter().filter(|&&degree| degree == 1).count(),
		degrees,
		num_unused: num_edges,
		salt: 0,
	};
	let mut best = Best { lower_bound: search.new_paths_bound(false), paths: usize::MAX, order: Vec::new() };

	//short tries that each break ties another way find the best order much sooner than one search that gets stuck deep
	//in a bad branch. the full search after them only has to prove it, and prunes more with the best they found
	const NUM_TRIES: u64 = 64;
	let is_proven = (0..NUM_TRIES).any(|salt| {
		search.salt = salt;
		run(&mut search, &mut best, Some(16 * num_edges), false, None)
	});
	if !is_proven {
		//the path cover is np-hard, so this can take very long. show that it is still going
		let bar = progress.map(|progress| {
			let bar = progress.add(ProgressBar::new_spinner()
				.with_style(ProgressStyle::with_template("{prefix:>5} {elapsed_precise} {spinner} {msg}").unwrap())
				.with_prefix("exact"));
			bar.enable_steady_tick(std::time::Duration::from_millis(200));
			bar.set_message(progress_message(num_edges, &best, 0));
			bar
		});
		search.salt = 0;
		run(&mut search, &mut best, None, true, bar.as_ref());
		if let Some(bar) = bar {
			bar.finish_and_clear();
		}
	}
	fn progress_message(num_edges: usize, best: &Best, num_steps: usize) -> String {
		format!("proving the order of {num_edges} color pairs | best {} runs, at least {} | {num_steps} steps", best.paths, best.lower_bound)
	}
	let best_order = best.order;
	debug_assert_eq!(best_order.len(), num_edges);
	best_order
}

pub fn draw(
	renderer: &mut impl Renderer,
	frame: &TermFrame,
	prev_frame: &mut Option<TermFrame>,
	losses: Option<&Image<Frac<u32>>>,
	max_batch_size: usize,
	loss: Frac<u32>,
	formatter: &impl Formatter,
	accelerator: AcceleratorKind,
	progress: Option<&MultiProgress>,
) {
	let batches = generate_batches(frame, prev_frame, losses, max_batch_size, loss, formatter);
	renderer.set_resolution(frame.size());
	draw_batches(renderer, batches, accelerator, progress);
}

/// `progress` gets a bar while the exact accelerator proves a slow frame
fn draw_batches(renderer: &mut impl Renderer, batches: Vec<Batch>, accelerator: AcceleratorKind, progress: Option<&MultiProgress>) {
	match accelerator {
		AcceleratorKind::Hashmap => {
			let mut accelerator = Accelerator::new();
			for batch in batches {
				accelerator.push(&Rc::new(BucketBatch::new(batch)));
			}
			accelerator.draw(renderer);
		},
		AcceleratorKind::Exact => ExactAccelerator::new(batches).draw(renderer, progress),
	}
}

struct WorkBatch {
	running: Batch,
	last_with_change: Batch,
}

impl WorkBatch {
	fn new(batch: Batch) -> Self {
		Self {
			running: batch.clone(),
			last_with_change: batch,
		}
	}
}

fn generate_batches(
	frame: &TermFrame,
	prev_frame: &mut Option<TermFrame>,
	losses: Option<&Image<Frac<u32>>>,
	max_batch_size: usize,
	loss: Frac<u32>,
	formatter: &impl Formatter
) -> Vec<Batch> {
	let mut output = Vec::new();

	fn push_batch(output: &mut Vec<Batch>, prev_frame: &mut Option<TermFrame>, frame: &TermFrame, batch: Batch) {
		if let Some(prev_frame) = prev_frame.as_mut() {
			for x in batch.pos.x..batch.pos.x + batch.chars.chars().count() {
				let pos = Point::new(x, batch.pos.y);
				prev_frame[pos] = frame[pos];
			}
		}
		output.push(batch);
	}

	/// assumes the input is canonical
	fn compute_char_batch_kind(c: &TermPixel) -> BatchKind {
		if c.sym.is_bg_only() {
			BatchKind::BgOnly
		} else if c.sym.is_fg_only() {
			BatchKind::FgOnly
		} else if c.sym.is_flippable() {
			BatchKind::Flippable
		} else {
			BatchKind::Unique
		}
	}

	for y in 0..frame.size().h {
		let mut work_batch = None::<WorkBatch>;
		for x in 0..frame.size().w {
			let pos = Point::new(x, y);
			let char = &frame[pos];

			let is_same_as_prev_frame = if let Some(prev_frame) = prev_frame.as_ref() {
				let char_prev = &prev_frame[pos];
				if loss == Frac::ZERO {
					char == char_prev //faster
				} else if let Some(losses) = losses {
					losses[pos] <= loss
				} else {
					char.compute_loss(char_prev, formatter) <= loss
				}
			} else {
				false
			};

			if is_same_as_prev_frame && work_batch.is_none() { continue; }

			let char = char.to_canonical();
			let char_batch_kind = compute_char_batch_kind(&char);

			if let Some(work_batch) = work_batch.as_mut() {
				let batch = &mut work_batch.running;

				//    c b   c b
				// P: F=F ∩ B=B //perfect
				// F: F=B ∩ B=F //flipped
				// I: F≠B ∪ B≠F //insert
				// 
				//    | U   | F   | BG  | FG  |
				// ---|-----|-----|-----|-----|
				//  U | P__ | PF_ | PF_ | PF_ |
				//  F | PF_ | PF_ | PF_ | PF_ |
				// BG | PF_ | PF_ | P_I | *FI |
				// FG | PF_ | PF_ | *FI | P_I |

				let matches = CondMatches {
					perfect: !(char_batch_kind.is_single_color() && batch.kind.is_single_color() && char_batch_kind != batch.kind), //a bg only and a fg only share no color slot, so the checks below pass on the slots neither uses. that is not a match, the char would draw with a color the batch never sets
					flipped: char_batch_kind != batch.kind || char_batch_kind == BatchKind::Flippable, //flip everywhere except along the diagonal, with the exception of the flippables intersection where we still flip
					insert: char_batch_kind.is_single_color() && batch.kind.is_single_color(), //if both are single colors, that leaves one color for each, so we can insert
				};

				let char_usage = char_batch_kind.get_color_usage();
				let batch_usage = batch.kind.get_color_usage();
				let bg_bg = (!char_usage.using_bg || !batch_usage.using_bg) || char.bg == batch.bg;
				let bg_fg = (!char_usage.using_bg || !batch_usage.using_fg) || char.bg == batch.fg;
				let fg_bg = (!char_usage.using_fg || !batch_usage.using_bg) || char.fg == batch.bg;
				let fg_fg = (!char_usage.using_fg || !batch_usage.using_fg) || char.fg == batch.fg;

				let perfect = matches.perfect && bg_bg && fg_fg;
				let flipped = matches.flipped && bg_fg && fg_bg;
				let insert = matches.insert && !match (char_batch_kind, batch.kind) {
					(BatchKind::BgOnly, BatchKind::BgOnly) => bg_bg,
					(BatchKind::BgOnly, BatchKind::FgOnly) => bg_fg,
					(BatchKind::FgOnly, BatchKind::BgOnly) => fg_bg,
					(BatchKind::FgOnly, BatchKind::FgOnly) => fg_fg,
					_ => unreachable!(),
				};

				let can_append = perfect || flipped || insert;
				if can_append && batch.chars.len() < max_batch_size {
					let is_cross_insert = insert && char_batch_kind != batch.kind;

					batch.kind = if char_batch_kind == BatchKind::Unique || batch.kind == BatchKind::Unique {
						BatchKind::Unique
					} else if matches.insert && (perfect || flipped) {
						batch.kind
					} else {
						if perfect {
							match batch.kind {
								BatchKind::BgOnly => batch.fg = char.fg,
								BatchKind::FgOnly => batch.bg = char.bg,
								_ => {},
							}
						}
						if flipped || insert {
							match (batch.kind, is_cross_insert) {
								(BatchKind::BgOnly, false) => batch.fg = char.bg,
								(BatchKind::FgOnly, false) => batch.bg = char.fg,
								(BatchKind::BgOnly, true) => batch.fg = char.fg,
								(BatchKind::FgOnly, true) => batch.bg = char.bg,
								_ => {},
							}
						}
						BatchKind::Flippable
					};
					
					let mut sym = char.sym;
					let is_flip = !perfect && (flipped || insert) && !is_cross_insert;
					if is_flip {
						if char_batch_kind == BatchKind::Unique { //if the char is unique, we need to flip the batch instead
							*batch = batch.flip();
						} else {
							sym = sym.flip().unwrap();
						}
					}

					batch.chars.push(sym.into());

					if !is_same_as_prev_frame {
						work_batch.last_with_change = work_batch.running.clone();
					}
					continue;
				}
			}
			
			if let Some(work_batch) = work_batch.take() {
				push_batch(&mut output, prev_frame, frame, work_batch.last_with_change);
			}
			if !is_same_as_prev_frame {
				debug_assert_lt!(x, frame.size().w);
				debug_assert_lt!(y, frame.size().h);
				work_batch = Some(WorkBatch::new(Batch {
					kind: char_batch_kind,
					pos: Point { x, y },
					bg: char.bg,
					fg: char.fg,
					chars: char::from(char.sym).to_string(),
				}));
			}
		}
		if let Some(work_batch) = work_batch {
			push_batch(&mut output, prev_frame, frame, work_batch.last_with_change);
		}
	}

	output
}

#[cfg(test)]
mod tests {
	use super::*;

	/// counts the color changes, like the cached renderer does
	struct CountingRenderer {
		bg: Option<PackedColor>,
		fg: Option<PackedColor>,
		num_color_changes: usize,
		num_sets: usize,
	}

	impl Renderer for CountingRenderer {
		fn get_resolution(&self) -> Size<usize> { Size::ZERO }
		fn set_resolution(&mut self, _value: Size<usize>) {}
		fn get_background(&self) -> PackedColor { self.bg.unwrap() }
		fn set_background(&mut self, value: PackedColor) {
			if self.bg != Some(value) { self.num_color_changes += 1; }
			self.bg = Some(value);
		}
		fn get_foreground(&self) -> PackedColor { self.fg.unwrap() }
		fn set_foreground(&mut self, value: PackedColor) {
			if self.fg != Some(value) { self.num_color_changes += 1; }
			self.fg = Some(value);
		}
		fn set(&mut self, _pos: &Point<usize>, _value: &str) { self.num_sets += 1; }
	}

	fn count(batches: &[Batch], accelerator: AcceleratorKind) -> CountingRenderer {
		let mut renderer = CountingRenderer { bg: None, fg: None, num_color_changes: 0, num_sets: 0 };
		draw_batches(&mut renderer, batches.to_vec(), accelerator, None);
		renderer
	}

	fn brute_force(batches: &[Batch]) -> usize {
		(0..batches.len()).permutations(batches.len()).map(|order| {
			let mut renderer = CountingRenderer { bg: None, fg: None, num_color_changes: 0, num_sets: 0 };
			let mut state = RenderState::new();
			for i in order {
				batches[i].draw_with_state(&mut renderer, &mut state);
			}
			renderer.num_color_changes
		}).min().unwrap()
	}

	fn random_batches(seed: &mut u64, len: usize, num_colors: u64) -> Vec<Batch> {
		let mut next = |n: u64| {
			*seed ^= *seed << 13;
			*seed ^= *seed >> 7;
			*seed ^= *seed << 17;
			*seed % n
		};
		(0..len).map(|i| Batch {
			kind: [BatchKind::Unique, BatchKind::Flippable, BatchKind::BgOnly, BatchKind::FgOnly][next(4) as usize],
			pos: Point::new(0, i),
			bg: PackedColor(next(num_colors) as u8),
			fg: PackedColor(next(num_colors) as u8),
			chars: " ".to_string(),
		}).collect()
	}

	#[test]
	fn exact_is_optimal() {
		let mut seed = 0x9e3779b97f4a7c15;
		for len in 0..=8 {
			for num_colors in [1, 2, 3, 5, 8] {
				for _ in 0..20 {
					let batches = random_batches(&mut seed, len, num_colors);
					let exact = count(&batches, AcceleratorKind::Exact);
					let hashmap = count(&batches, AcceleratorKind::Hashmap);
					assert_eq!(exact.num_sets, batches.len());
					assert_eq!(exact.num_color_changes, brute_force(&batches));
					assert!(exact.num_color_changes <= hashmap.num_color_changes);
				}
			}
		}
	}

	#[test]
	fn exact_handles_many_groups() {
		let mut seed = 0x2545f4914f6cdd1d;
		//sparse frames (many colors per batch) can take very long to prove, so these are dense
		for (len, num_colors) in [(2000, 6), (3000, 16)] {
			let batches = random_batches(&mut seed, len, num_colors);
			let exact = count(&batches, AcceleratorKind::Exact);
			let hashmap = count(&batches, AcceleratorKind::Hashmap);
			assert_eq!(exact.num_sets, batches.len());
			assert!(exact.num_color_changes <= hashmap.num_color_changes);
			eprintln!("{len} batches, {num_colors} colors: exact {} vs hashmap {} color changes", exact.num_color_changes, hashmap.num_color_changes);
		}
	}
}
