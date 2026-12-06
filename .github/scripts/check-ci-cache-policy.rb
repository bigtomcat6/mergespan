#!/usr/bin/env ruby
# SPDX-License-Identifier: AGPL-3.0-only
#
# Repository-wide workflow and cache-writer guard.
#
# The required lint job runs this so a future workflow edit cannot quietly add
# a privileged event route or a cache writer outside the trusted main-only
# warmer. It uses Ruby's stdlib Psych parser, which the fixed GitHub-hosted
# ubuntu-24.04 image provides as part of Ruby; PyYAML is not part of that
# image's tool contract.
#
# The checker is deliberately limited to the three requested rules:
#   1. No workflow may use pull_request_target, workflow_run or issue_comment.
#   2. A full actions/cache or actions/cache/save step is a writer. Only
#      .github/workflows/ci-cache.yml (the push-to-main warmer) may use one.
#   3. The warmer must exist, parse, and be triggered by exactly one push to
#      main, with no tags, paths, branches-ignore or extra triggers.
#
# Safe actions/cache/restore usage is not restricted here. This checker also
# does not enforce a caller's cache opt-in; those remain explicit workflow
# decisions.
#
# Workflows and composite actions are inspected structurally: only
# `jobs.*.steps[*].uses` and `runs.steps[*].uses` are action calls. A `uses`
# key inside env/with data is not an action call. Action files are discovered
# as `action.yml` / `action.yaml` anywhere in the repository, not only under
# .github. Git lists tracked and non-ignored untracked metadata, so ignored
# build output is skipped without exempting tracked files in those directories.
#
# YAML aliases are accepted. The trigger key is matched by its exact YAML key
# token `on` (quoted or plain), not by any arbitrary top-level boolean key.

require 'open3'
require 'psych'

class PolicyChecker
  FORBIDDEN_TRIGGERS = %w[pull_request_target workflow_run issue_comment].freeze
  WARMER_REL = '.github/workflows/ci-cache.yml'.freeze
  WRITER_REF = /\Aactions\/cache(?:\/save)?@/i

  def initialize(root)
    @root = File.expand_path(root).b
    @errors = []
    @workflows = {}
  end

  def run
    if (paths = repository_paths)
      check_workflows(paths)
      check_actions(paths)
      check_warmer
    end

    if @errors.empty?
      puts 'ci cache and workflow policy passed'
      true
    else
      @errors.each { |error| warn error }
      false
    end
  end

  private

  def relative(path)
    path.delete_prefix("#{@root}/")
  end

  def workflow_dir
    File.join(@root, '.github', 'workflows')
  end

  def warmer_path
    File.join(@root, WARMER_REL)
  end

  def repository_paths
    output, stderr, status = Open3.capture3('git', 'ls-files', '-z', '--cached', '--others', '--exclude-standard',
                                            chdir: @root, binmode: true)
    return output.split("\0").uniq.sort if status.success?

    @errors << "cannot list repository files with git ls-files: #{stderr.empty? ? status : stderr.strip}"
    nil
  rescue SystemCallError => exception
    @errors << "cannot list repository files with git ls-files: #{exception.message}"
    nil
  end

  def error(path, message)
    @errors << "#{relative(path)}: #{message}"
  end

  def parse(path)
    text = File.read(path)
    ast = Psych.parse(text)
    document = Psych.safe_load(text, aliases: true)

    if document.nil? || document == false
      error(path, 'empty YAML document')
      return nil
    end
    unless document.is_a?(Hash)
      error(path, 'document root must be a mapping')
      return nil
    end

    [ast, document]
  rescue Psych::Exception => exception
    error(path, "invalid YAML: #{exception.message}")
    nil
  rescue Errno::ENOENT => exception
    error(path, "cannot read: #{exception.message}")
    nil
  end

  def top_level_pairs(ast)
    return [] unless ast.is_a?(Psych::Nodes::Document)

    root = ast.root
    return [] unless root.is_a?(Psych::Nodes::Mapping)

    root.children.each_slice(2).to_a
  end

  # Returns [true, value] when exactly one exact `on` key exists, or
  # [false, nil] after recording why the key is missing/ambiguous. The AST
  # value is the literal YAML key token, so a plain or quoted `on` matches
  # while an unrelated top-level `true:` key does not.
  def exact_on_value(path, ast, document)
    pairs = top_level_pairs(ast)
    on_pairs = pairs.select do |key_node, _value_node|
      key_node.is_a?(Psych::Nodes::Scalar) && key_node.value == 'on'
    end

    if on_pairs.empty?
      error(path, 'workflow must have an exact on trigger key')
      return [false, nil]
    end
    if on_pairs.length > 1
      error(path, 'workflow has a duplicate on trigger key')
      return [false, nil]
    end

    key_tokens = pairs.map do |key_node, _value_node|
      key_node.value if key_node.is_a?(Psych::Nodes::Scalar)
    end.compact
    if key_tokens.include?('on') && key_tokens.include?('true')
      error(path, 'workflow has an ambiguous boolean on trigger key')
      return [false, nil]
    end
    if document.key?('on') && document.key?(true)
      error(path, 'workflow has an ambiguous boolean on trigger key')
      return [false, nil]
    end

    [true, document.key?('on') ? document['on'] : document[true]]
  end

  def trigger_names(value)
    case value
    when String
      [value]
    when Array
      value.map(&:to_s)
    when Hash
      value.keys.map(&:to_s)
    else
      []
    end
  end

  def check_workflows(paths)
    unless Dir.exist?(workflow_dir)
      @errors << '.github/workflows is required'
      return
    end

    paths.each do |relative_path|
      next unless File.dirname(relative_path) == '.github/workflows' &&
                  %w[.yml .yaml].include?(File.extname(relative_path))

      path = File.join(@root, relative_path)
      next unless File.file?(path)

      parsed = parse(path)
      @workflows[path] = parsed
      next unless parsed

      ast, document = parsed
      ok, on_value = exact_on_value(path, ast, document)

      if ok
        if on_value.nil? || on_value == '' || on_value == [] || on_value == {}
          error(path, 'on trigger must not be empty')
        else
          trigger_names(on_value).each do |trigger|
            next unless FORBIDDEN_TRIGGERS.include?(trigger)

            error(path, "forbidden trigger '#{trigger}'; " \
                        'pull_request_target, workflow_run and issue_comment are not allowed')
          end
        end
      end

      check_workflow_steps(path, document)
    end
  end

  def check_workflow_steps(path, document)
    return unless document.key?('jobs')

    jobs = document['jobs']
    unless jobs.is_a?(Hash)
      error(path, 'jobs must be a mapping')
      return
    end

    jobs.each do |name, job|
      unless job.is_a?(Hash)
        error(path, "job #{name} must be a mapping")
        next
      end
      next unless job.key?('steps')

      steps = job['steps']
      unless steps.is_a?(Array)
        error(path, "job #{name} steps must be a list")
        next
      end

      steps.each_with_index do |step, index|
        unless step.is_a?(Hash)
          error(path, "job #{name} step #{index + 1} must be a mapping")
          next
        end
        check_writer_step(path, step)
      end
    end
  end

  def check_actions(paths)
    paths.each do |relative_path|
      next unless %w[action.yml action.yaml].include?(File.basename(relative_path))

      path = File.join(@root, relative_path)
      next unless File.file?(path)

      parsed = parse(path)
      next unless parsed

      _ast, document = parsed
      next unless document.key?('runs')

      runs = document['runs']
      unless runs.is_a?(Hash)
        error(path, 'runs must be a mapping')
        next
      end
      next unless runs.key?('steps')

      steps = runs['steps']
      unless steps.is_a?(Array)
        error(path, 'runs.steps must be a list')
        next
      end

      steps.each_with_index do |step, index|
        unless step.is_a?(Hash)
          error(path, "runs.steps entry #{index + 1} must be a mapping")
          next
        end
        check_writer_step(path, step)
      end
    end
  end

  def check_writer_step(path, step)
    use = step['uses']
    return unless use.is_a?(String)

    use = use.strip
    return unless use.match?(WRITER_REF)
    return if relative(path) == WARMER_REL

    error(path, "cache writer is only allowed in #{WARMER_REL}: #{use}")
  end

  def check_warmer
    unless @workflows.key?(warmer_path)
      @errors << "#{WARMER_REL} is required"
      return
    end

    parsed = @workflows[warmer_path]
    # A malformed or empty warmer was already reported by parse(). Do not
    # silently accept it just because it produced no trigger data.
    return unless parsed

    ast, document = parsed
    ok, on_value = exact_on_value(warmer_path, ast, document)
    unless ok && on_value.is_a?(Hash) && on_value.keys.map(&:to_s) == ['push']
      error(warmer_path, 'must have exactly one push trigger')
      return
    end

    push = on_value['push']
    unless push.is_a?(Hash) && push.keys.map(&:to_s) == ['branches']
      error(warmer_path, 'push must configure only branches')
      return
    end

    return if push['branches'] == ['main']

    error(warmer_path, 'push branches must be exactly [main]')
  end
end

checker = PolicyChecker.new(ARGV[0] || File.join(__dir__, '..', '..'))
exit(checker.run ? 0 : 1)
