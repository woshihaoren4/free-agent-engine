use super::*;

pub(super) fn preflight(
    config: &SingleAgentCompressionConfig,
    records: &[Record],
) -> anyhow::Result<Option<VecDeque<Vec<String>>>> {
    // Use the smallest sufficient decimal width for total_segments. Within a
    // width, the actual number does not affect the byte estimate.
    let mut limit = 1;
    loop {
        if let Some(segments) = pack(config, records, limit, true)? {
            return Ok(Some(segments));
        }
        if limit > 1
            && let Some(segments) = pack(config, records, limit, false)?
        {
            return Ok(Some(segments));
        }
        if limit == config.max_segments {
            return Ok(None);
        }
        limit = if limit == 1 {
            9.min(config.max_segments)
        } else {
            limit
                .saturating_mul(10)
                .saturating_add(9)
                .min(config.max_segments)
        };
    }
}

struct SegmentPacker<'a> {
    config: &'a SingleAgentCompressionConfig,
    limit: usize,
    segments: VecDeque<Vec<String>>,
    current: Vec<String>,
    preserve_groups: bool,
}

impl SegmentPacker<'_> {
    fn fits(&self, messages: &[String]) -> anyhow::Result<bool> {
        self.config
            .fits(self.segments.len() + 1, self.limit, None, messages)
    }

    fn try_add(&mut self, messages: &[String]) -> anyhow::Result<bool> {
        if self.segments.len() >= self.limit {
            return Ok(false);
        }
        if self.config.fits_iter(
            self.segments.len() + 1,
            self.limit,
            None,
            self.current.iter().chain(messages).map(String::as_str),
        )? {
            self.current.extend_from_slice(messages);
            return Ok(true);
        }
        Ok(false)
    }

    fn advance(&mut self) -> bool {
        if !self.current.is_empty() {
            self.segments.push_back(std::mem::take(&mut self.current));
        }
        self.segments.len() < self.limit
    }

    fn add_record(&mut self, record: &Record, encoded: &str) -> anyhow::Result<bool> {
        if self.try_add(&[encoded.to_owned()])? {
            return Ok(true);
        }
        let body = record.fragment_body();
        // Keep an entire record if it can fit alone in the next segment.
        if (self.preserve_groups || body.as_deref().is_none_or(str::is_empty))
            && !self.current.is_empty()
            && self.segments.len() + 1 < self.limit
            && self.config.fits(
                self.segments.len() + 2,
                self.limit,
                None,
                &[encoded.to_owned()],
            )?
        {
            self.advance();
            return self.try_add(&[encoded.to_owned()]);
        }
        let Some(body) = body else {
            return Ok(false);
        };
        let mut remaining = body.as_ref();
        let mut part = 1;
        while !remaining.is_empty() {
            if part == 1 && self.current.is_empty() && self.try_add(&[encoded.to_owned()])? {
                return Ok(true);
            }
            let boundaries: Vec<_> = remaining
                .char_indices()
                .map(|(i, _)| i)
                .chain([remaining.len()])
                .take_while(|&i| i <= self.config.max_context_tokens)
                .collect();
            let mut low = 1;
            let mut high = boundaries.len() - 1;
            let mut best = None;
            while low <= high {
                let middle = low + (high - low) / 2;
                let fragment = record.fragment(part, &remaining[..boundaries[middle]])?;
                self.current.push(fragment);
                let fits = self.fits(&self.current)?;
                let fragment = self.current.pop().expect("added fragment");
                if fits {
                    best = Some((boundaries[middle], fragment));
                    low = middle + 1;
                } else {
                    high = middle - 1;
                }
            }
            if let Some((end, fragment)) = best {
                self.current.push(fragment);
                remaining = &remaining[end..];
                part += 1;
            } else if self.current.is_empty() {
                return Ok(false);
            }
            if !remaining.is_empty() && !self.advance() {
                return Ok(false);
            }
        }
        Ok(part > 1)
    }
}

fn pack(
    config: &SingleAgentCompressionConfig,
    records: &[Record],
    limit: usize,
    preserve_groups: bool,
) -> anyhow::Result<Option<VecDeque<Vec<String>>>> {
    let mut packer = SegmentPacker {
        config,
        limit,
        segments: VecDeque::new(),
        current: Vec::new(),
        preserve_groups,
    };
    let encoded = records
        .iter()
        .map(Record::encode)
        .collect::<anyhow::Result<Vec<_>>>()?;
    if packer.try_add(&encoded)? {
        packer.advance();
        // An empty hook result still forms a valid one-segment envelope.
        if packer.segments.is_empty() {
            packer.segments.push_back(Vec::new());
        }
        return Ok(Some(packer.segments));
    }

    let mut first = 0;
    while first < records.len() {
        let group = records[first].group;
        let end = first
            + records[first..]
                .iter()
                .take_while(|record| record.group == group)
                .count();
        let batch = &encoded[first..end];
        if packer.try_add(batch)? {
            first = end;
            continue;
        }
        if preserve_groups
            && !packer.current.is_empty()
            && packer.segments.len() + 1 < limit
            && config.fits(packer.segments.len() + 2, limit, None, batch)?
        {
            packer.advance();
            packer.try_add(batch)?;
        } else {
            for (record, content) in records[first..end].iter().zip(batch) {
                if !packer.add_record(record, content)? {
                    return Ok(None);
                }
            }
        }
        first = end;
    }
    packer.advance();
    Ok((!packer.segments.is_empty()).then_some(packer.segments))
}
